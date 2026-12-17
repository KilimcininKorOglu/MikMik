use std::f64::consts::PI;
use std::time::Instant;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;

use super::markdown::Theme;
use super::misc_panels::{self, MiscPanel};
use super::{App, QueuedInput, SubmissionOrigin, UiItem};
use crate::api::ContentBlock;
use crate::goal;
use crate::session::Session;

const GOAL_GLYPH: &str = "\u{25ce}";
const PULSE_FRAMES: u128 = 20;
const PULSE_FRAME_MS: u128 = 4000 / PULSE_FRAMES;
const PULSE_DEPTH: f64 = 0.18;

fn command_block(args: &str) -> String {
    format!("<command-name>/goal</command-name>\n            <command-message>goal</command-message>\n            <command-args>{args}</command-args>")
}

fn echo(args: &str) -> String {
    format!("/goal {args}").trim_end().to_string()
}

impl App {
    pub(super) fn service_goal_retry(&mut self) {
        let busy = self.streaming || self.agent.is_some() || self.local_command_running() || self.dialog_active();
        let now = crate::quota_state::now_ms() as u64;
        // Both timers bring a pass round when they come due.
        if let Some(at) = crate::goal_checkin::next_fire_ms().into_iter().chain(goal::next_check_in_ms()).min() {
            super::frame_clock::pass_at(std::time::Instant::now() + std::time::Duration::from_millis(at.saturating_sub(now)));
        }
        if let Some(body) = crate::goal_checkin::due(&self.rt, now, busy, self.rt.has_pending_notification()) {
            self.submit_blocks(String::new(), vec![body], SubmissionOrigin::AutoContinuation, None);
            return;
        }
        if busy {
            return;
        }
        let Some(body) = goal::due_check_in(now) else { return };
        self.submit_blocks(String::new(), vec![body], SubmissionOrigin::AutoContinuation, None);
    }

    pub(super) fn goal_command(&mut self, args: &str) {
        let Some(reply) = goal::interactive(&self.rt, args) else {
            self.misc_panel = Some(MiscPanel::Goal);
            self.repin();
            return;
        };
        let Some(meta) = &reply.query else {
            self.record_goal_marker(reply.marker);
            self.goal_note(args, reply.text);
            return;
        };
        if self.beside_turn() {
            // Typed while a turn runs, the command's query waits in the input
            // queue: the queue row goes first, then the marker, and the turn
            // starts once the running one ends (`promptSource: "system"`,
            // `origin.kind: "auto-continuation"`).
            self.queue_goal_query(&reply);
            return;
        }
        // `shouldQuery` without `display: "system"`: the command, its output
        // and the meta prompt are the turn's user messages. The command's
        // marker (`applyMessageOp`'s `append`) follows the prompt's snapshot
        // and precedes its rows.
        let meta = meta.clone();
        let marker = reply.marker;
        let error = self.record_goal_rows(|session| {
            session.record_interactive_command_query_with_marker("goal", args, &reply.text, &meta, marker)
        });
        if let Some(error) = error {
            self.push_notice(format!("Could not record /goal in the session transcript: {error}"));
        }
        let stdout = format!("<local-command-stdout>{}</local-command-stdout>", reply.text);
        self.items.push(UiItem::CommandResult(reply.text));
        self.submit_blocks(echo(args), vec![format!("{}\n", command_block(args)), format!("{stdout}\n"), meta], SubmissionOrigin::CommandQuery, None);
    }

    fn queue_goal_query(&mut self, reply: &goal::Reply) {
        let Some(meta) = &reply.query else { return };
        let error = self.record_goal_rows(|session| {
            session.record_enqueue(&reply.text);
            Ok(())
        });
        if let Some(error) = error {
            self.push_notice(format!("Could not record the queued /goal in the session transcript: {error}"));
        }
        self.record_goal_marker(reply.marker.clone());
        self.context_queue.push_back(QueuedInput::CommandQuery {
            display: reply.text.clone(),
            blocks: vec![format!("{meta}\n"), reply.text.clone()],
            dequeued: false,
            meta_recorded: false,
        });
        self.repin();
    }

    pub(super) fn record_queued_meta(&self, meta: &str) -> Option<String> {
        self.record_goal_rows(|session| session.record_queued_meta(meta))
    }

    pub(super) fn record_queued_query(&self, display: &str) -> Option<String> {
        let permission_mode = self.rt.policy.lock().map_or_else(|error| error.into_inner().mode.as_str().to_string(), |policy| policy.mode.as_str().to_string());
        self.record_goal_rows(|session| session.record_queued_query(display, &permission_mode))
    }

    pub(super) fn goal_twin(&mut self, args: &str, sent_uuid: Option<&str>) {
        let reply = goal::command(&self.rt, args);
        self.record_goal_marker(reply.marker);
        let error = self.record_goal_rows(|session| {
            session.record_interactive_twin("goal", args, &reply.text, sent_uuid, reply.query.as_deref())
        });
        if let Some(error) = error {
            self.push_notice(format!("Could not record /goal in the session transcript: {error}"));
        }
        self.context_pending.push(ContentBlock::text(command_block(args)));
        self.context_pending.push(ContentBlock::text(format!("<local-command-stdout>{}</local-command-stdout>\n", reply.text)));
        self.items.push(UiItem::CommandResult(reply.text));
        match reply.query {
            Some(meta) => self.submit_blocks(echo(args), vec![meta], SubmissionOrigin::CommandQuery, None),
            None => {
                self.hint_at = Instant::now();
                self.repin();
            }
        }
    }

    fn record_goal_marker(&mut self, marker: Option<Value>) {
        let Some(marker) = marker else { return };
        if let Ok(mut guard) = self.rt.session.lock() {
            if let Some(session) = guard.as_mut() {
                if session.flush_fork_state().is_ok() {
                    session.record_goal_marker(marker);
                }
            }
        }
    }

    pub(super) fn record_goal_rows(&self, record: impl FnOnce(&mut Session) -> anyhow::Result<()>) -> Option<String> {
        match self.rt.session.lock() {
            Ok(mut guard) => guard.as_mut().and_then(|session| record(session).err().map(|error| error.to_string())),
            Err(error) => Some(error.to_string()),
        }
    }

    pub(super) fn drain_queued_goal(&mut self) {
        let pending = self.context_queue.iter()
            .filter(|queued| matches!(queued, QueuedInput::CommandQuery { dequeued: false, .. }))
            .count();
        if pending == 0 {
            return;
        }
        for _ in 0..pending {
            if let Some(error) = self.record_goal_rows(|session| { session.record_dequeue(); Ok(()) }) {
                self.push_notice(format!("Could not record the queued /goal in the session transcript: {error}"));
                return;
            }
        }
        for queued in self.context_queue.iter_mut() {
            if let QueuedInput::CommandQuery { dequeued, .. } = queued {
                *dequeued = true;
            }
        }
    }

    pub(super) fn record_queued_goal_meta(&mut self) {
        let Some(meta) = self.context_queue.iter().find_map(|queued| match queued {
            QueuedInput::CommandQuery { blocks, meta_recorded: false, .. } =>
                blocks.first().map(|block| block.strip_suffix('\n').unwrap_or(block).to_string()),
            _ => None,
        }) else { return };
        if let Some(error) = self.record_queued_meta(&meta) {
            self.push_notice(format!("Could not record the queued /goal in the session transcript: {error}"));
            return;
        }
        for queued in self.context_queue.iter_mut() {
            if let QueuedInput::CommandQuery { meta_recorded, .. } = queued {
                if !*meta_recorded {
                    *meta_recorded = true;
                    break;
                }
            }
        }
    }

    fn goal_note(&mut self, args: &str, text: String) {
        let error = self.record_goal_rows(|session| session.record_interactive_local("goal", args, &text));
        if let Some(error) = error {
            self.push_notice(format!("Could not record /goal in the session transcript: {error}"));
        }
        self.goal_context(args, &text);
        self.items.push(UiItem::CommandResult(text));
        self.hint_at = Instant::now();
        self.repin();
    }

    fn goal_context(&mut self, args: &str, text: &str) {
        self.context_pending.push(ContentBlock::text(format!("{}\n", command_block(args))));
        self.context_pending.push(ContentBlock::text(format!("<local-command-stdout>{text}</local-command-stdout>\n")));
    }
}

pub(super) fn panel_lines(app: &App, width: usize) -> Vec<Line<'static>> {
    let theme = &app.theme;
    let dim = theme.dim_style();
    let inner = width.saturating_sub(4).max(1);
    let indent = |spans: Vec<Span<'static>>| Line::from([vec![Span::raw("  ")], spans].concat());
    let head = |title: &str, subtitle: &str| {
        let mut out = vec![
            Line::from(Span::raw("\u{2500}".repeat(width))),
            indent(vec![Span::styled(title.to_string(), Style::default().add_modifier(Modifier::BOLD))]),
        ];
        if !subtitle.is_empty() {
            out.push(indent(vec![Span::styled(subtitle.to_string(), dim)]));
        }
        out
    };
    let finish = |mut out: Vec<Line<'static>>| {
        out.push(Line::default());
        out.push(indent(vec![Span::styled("esc to close", dim)]));
        out
    };
    if let Some(active) = goal::active() {
        let mut out = head("Goal active", &goal::running_parts(&app.rt, &active).join(" \u{b7} "));
        out.push(Line::default());
        let mut rows = vec![("Goal", active.condition.as_str())];
        if let Some(reason) = &active.last_reason {
            rows.push(("Last check", goal::first_line(reason.trim())));
        }
        property_rows(&mut out, &rows, inner, theme);
        out.push(Line::default());
        out.push(indent(vec![Span::styled("/goal clear to stop this goal early", dim)]));
        return finish(out);
    }
    let statuses = app.items.iter().filter_map(|item| match item {
        UiItem::GoalStatus(attachment) => Some(attachment),
        _ => None,
    });
    if let Some(achieved) = goal::last_achieved(statuses) {
        let parts = goal::run_parts(achieved.duration_ms, achieved.iterations, achieved.tokens);
        let mut out = head("Goal", &parts.join(" \u{b7} "));
        out.push(Line::default());
        out.push(indent(vec![
            Span::styled("\u{2714}", Style::default().fg(theme.success)),
            Span::raw(" "),
            Span::styled("Goal achieved", Style::default().fg(theme.success)),
        ]));
        for row in misc_panels::wrap(&achieved.condition, inner.saturating_sub(2).max(1)) {
            out.push(indent(vec![Span::raw("  "), Span::styled(row, dim)]));
        }
        out.push(Line::default());
        out.push(indent(vec![Span::styled("/goal <condition> to set another goal", dim)]));
        return finish(out);
    }
    let mut out = head("Goal", "");
    out.push(Line::default());
    out.push(indent(vec![Span::styled("No goal set", dim)]));
    out.push(indent(vec![Span::styled("/goal <condition> to set one", dim)]));
    finish(out)
}

fn property_rows(out: &mut Vec<Line<'static>>, rows: &[(&str, &str)], inner: usize, _theme: &Theme) {
    let label_width = rows.iter().map(|(label, _)| label.chars().count() + 1).max().unwrap_or(0);
    let lead = label_width + 2;
    let cap = inner.saturating_sub(lead).max(1);
    for (label, value) in rows {
        let wrapped = value.split('\n').flat_map(|line| misc_panels::wrap(line, cap));
        for (index, row) in wrapped.enumerate() {
            let first = if index == 0 {
                Span::styled(
                    format!("{label}:{}", " ".repeat(label_width - label.chars().count() - 1)),
                    Style::default().add_modifier(Modifier::BOLD),
                )
            } else {
                Span::raw(" ".repeat(label_width))
            };
            out.push(Line::from(vec![Span::raw("  "), first, Span::raw("  "), Span::raw(row)]));
        }
    }
}

pub(super) fn status_lines(attachment: &Value, verbose: bool, width: u16, theme: &Theme, lines: &mut Vec<Line<'static>>) {
    let dim = theme.dim_style();
    let met = attachment.get("met").and_then(Value::as_bool) == Some(true);
    let failed = attachment.get("failed").and_then(Value::as_bool) == Some(true);
    let number = |key: &str| attachment.get(key).and_then(Value::as_u64);
    let text = |key: &str| attachment.get(key).and_then(Value::as_str).filter(|text| !text.is_empty());
    let parts = if met || failed {
        goal::run_parts(number("durationMs"), number("iterations"), number("tokens"))
    } else {
        Vec::new()
    };
    let (icon, icon_style, label, label_style) = if failed {
        ("\u{2718}", Style::default().fg(theme.error), "Goal could not be achieved", Style::default().fg(theme.error))
    } else if met {
        ("\u{2714}", Style::default().fg(theme.success), "Goal achieved", Style::default())
    } else {
        ("\u{25ef}", dim, "Goal not yet met\u{2026} continuing", dim)
    };
    if !lines.is_empty() {
        lines.push(Line::from(""));
    }
    let mut row = vec![Span::styled(icon, icon_style), Span::styled(" ", icon_style), Span::styled(label, label_style)];
    if !parts.is_empty() {
        row.push(Span::styled(format!(" ({})", parts.join(" \u{b7} ")), dim));
    }
    lines.push(Line::from(row));
    let cap = (width as usize).saturating_sub(2).max(1);
    let mut indented = |text: &str| {
        for row in text.split('\n').flat_map(|line| misc_panels::wrap(line, cap)) {
            lines.push(Line::from(vec![Span::raw("  "), Span::styled(row, dim)]));
        }
    };
    let reason = text("reason");
    if let Some(reason) = reason.filter(|_| failed) {
        indented(reason);
    }
    if verbose {
        indented(&format!("Goal: {}", text("condition").unwrap_or_default()));
        if let Some(reason) = reason.filter(|_| !failed) {
            indented(&format!("Reason: {reason}"));
        }
    }
}

fn clock_text() -> Option<String> {
    let active = goal::active()?;
    let elapsed = goal::elapsed_ms(&active);
    Some(if elapsed < 1000 {
        format!("{GOAL_GLYPH} /goal active")
    } else {
        format!("{GOAL_GLYPH} /goal active ({})", goal::most_significant(elapsed))
    })
}

pub(super) fn footer_clock_extra() -> usize {
    clock_text().map_or(0, |text| bun_width::width(text.as_str()) + 3)
}

pub(super) fn clock_spans(theme: &Theme) -> Option<Vec<Span<'static>>> {
    footer_clock(theme).map(|(spans, _)| spans)
}

pub(super) fn feedback_row(notice: Option<String>, room: usize) -> Option<String> {
    compose_feedback(notice.as_deref(), clock_text().as_deref(), room)
}

fn compose_feedback(notice: Option<&str>, clock: Option<&str>, room: usize) -> Option<String> {
    let Some(clock) = clock else { return notice.map(str::to_string) };
    let Some(notice) = notice else { return Some(clock.to_string()) };
    let budget = room.saturating_sub(bun_width::width(clock) + 3);
    if budget < 2 {
        return Some(clock.to_string());
    }
    let notice = if bun_width::width(notice) > budget { cut_with_ellipsis(notice, budget) } else { notice.to_string() };
    Some(format!("{notice} \u{b7} {clock}"))
}

fn cut_with_ellipsis(text: &str, cells: usize) -> String {
    if bun_width::width(text) <= cells {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let width = bun_width::CharWidth::width(ch).unwrap_or(0);
        if used + width > cells.saturating_sub(1) {
            break;
        }
        used += width;
        out.push(ch);
    }
    out.push('\u{2026}');
    out
}

fn footer_clock(theme: &Theme) -> Option<(Vec<Span<'static>>, usize)> {
    let text = clock_text()?;
    // The clock pulses and counts: it changes from one pass to the next.
    super::frame_clock::live();
    let cells = bun_width::width(text.as_str());
    Some((vec![Span::styled(text, Style::default().fg(pulse(theme.suggestion)))], cells))
}

fn pulse(color: Color) -> Color {
    let Color::Rgb(r, g, b) = color else { return color };
    let frame = (super::process_elapsed().as_millis() / PULSE_FRAME_MS) % PULSE_FRAMES;
    let mut shade = 0.5 - 0.5 * (2.0 * PI * frame as f64 / PULSE_FRAMES as f64).cos();
    if crate::runtime_env::var("TERM_PROGRAM").as_deref() == Ok("vscode") {
        shade = (shade * 8.0).round() / 8.0;
    }
    let depth = PULSE_DEPTH * shade;
    let mix = |channel: u8| (f64::from(channel) * (1.0 - depth)).round() as u8;
    Color::Rgb(mix(r), mix(g), mix(b))
}

pub(super) fn attach_footer_clock(right: &mut Vec<(Vec<Span<'static>>, usize)>, notices: &[usize], theme: &Theme) {
    let Some((clock, cells)) = footer_clock(theme) else { return };
    let added = cells + 3;
    let Some(&last) = notices.last() else {
        match right.last_mut() {
            None => right.push((clock, cells)),
            Some(entry) => {
                entry.0.push(Span::styled(" \u{b7} ", theme.dim_style()));
                entry.0.extend(clock);
                entry.1 += added;
            }
        }
        return;
    };
    for &index in notices.iter().filter(|index| **index != last) {
        right[index].0.push(Span::raw(" ".repeat(added)));
        right[index].1 += added;
    }
    right[last].0.push(Span::styled(" \u{b7} ", theme.dim_style()));
    right[last].0.extend(clock);
    right[last].1 += added;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn text(lines: &[Line<'static>]) -> Vec<String> {
        lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect()
    }

    #[test]
    fn verdict_rows_follow_the_attachment_renderer() {
        let theme = Theme::for_name_with_color_level("dark", 3);
        let met = json!({"type": "goal_status", "met": true, "condition": "tests pass", "reason": "all green", "iterations": 3, "durationMs": 125_000, "tokens": 1400});
        let mut lines = Vec::new();
        status_lines(&met, false, 80, &theme, &mut lines);
        assert_eq!(text(&lines), ["\u{2714} Goal achieved (2m \u{b7} 3 turns \u{b7} 1.4k tokens)"]);
        let mut lines = Vec::new();
        status_lines(&met, true, 80, &theme, &mut lines);
        assert_eq!(text(&lines)[1..], ["  Goal: tests pass", "  Reason: all green"]);
        let failed = json!({"type": "goal_status", "met": false, "failed": true, "condition": "x", "reason": "cannot"});
        let mut lines = Vec::new();
        status_lines(&failed, false, 80, &theme, &mut lines);
        assert_eq!(text(&lines), ["\u{2718} Goal could not be achieved", "  cannot"]);
        let unmet = json!({"type": "goal_status", "met": false, "condition": "x", "reason": "not yet"});
        let mut lines = Vec::new();
        status_lines(&unmet, false, 80, &theme, &mut lines);
        assert_eq!(text(&lines), ["\u{25ef} Goal not yet met\u{2026} continuing"]);
    }

    #[test]
    fn the_gap_after_the_marker_carries_the_markers_colour() {
        let theme = Theme::for_name_with_color_level("dark", 3);
        for (attachment, colour) in [
            (json!({"type": "goal_status", "met": true, "iterations": 1}), theme.success),
            (json!({"type": "goal_status", "met": false, "failed": true}), theme.error),
            (json!({"type": "goal_status", "met": false}), theme.dim),
        ] {
            let mut lines = Vec::new();
            status_lines(&attachment, false, 80, &theme, &mut lines);
            let row = lines.last().unwrap();
            assert_eq!(row.spans[1].content, " ");
            assert_eq!(row.spans[1].style.fg, Some(colour));
        }
    }

    #[test]
    fn run_figures_are_compact_and_pluralised() {
        assert_eq!(goal::run_parts(None, Some(1), None), ["1 turn"]);
        assert_eq!(goal::run_parts(Some(0), Some(2), Some(40)), ["0s", "2 turns", "40 tokens"]);
        assert_eq!(goal::run_parts(Some(125_000), None, Some(1400)), ["2m", "1.4k tokens"]);
        assert!(goal::run_parts(None, None, None).is_empty());
    }

    #[test]
    fn the_feedback_row_carries_the_clock_after_the_notice() {
        let notice = "stop hook problem \u{b7} ctrl+o to see";
        let clock = "\u{25ce} /goal active (0s)";
        assert_eq!(compose_feedback(None, None, 96), None);
        assert_eq!(compose_feedback(Some(notice), None, 96).as_deref(), Some(notice));
        assert_eq!(compose_feedback(None, Some(clock), 96).as_deref(), Some(clock));
        assert_eq!(
            compose_feedback(Some(notice), Some(clock), 96).as_deref(),
            Some("stop hook problem \u{b7} ctrl+o to see \u{b7} \u{25ce} /goal active (0s)"),
        );
        let narrow = compose_feedback(Some(notice), Some(clock), 50).unwrap();
        assert_eq!(narrow, "stop hook problem \u{b7} ctrl+o \u{2026} \u{b7} \u{25ce} /goal active (0s)");
        assert_eq!(bun_width::width(narrow.as_str()), 50);
        assert_eq!(compose_feedback(Some(notice), Some(clock), 20).as_deref(), Some(clock));
    }

    #[test]
    fn property_rows_align_their_values() {
        let theme = Theme::for_name_with_color_level("dark", 3);
        let mut out = Vec::new();
        property_rows(&mut out, &[("Goal", "tests pass"), ("Last check", "one two three four")], 24, &theme);
        assert_eq!(
            text(&out),
            ["  Goal:        tests pass", "  Last check:  one two", "               three four"],
        );
    }

    #[test]
    fn a_notice_that_fits_is_not_cut() {
        assert_eq!(cut_with_ellipsis("tests pass", 20), "tests pass");
        assert_eq!(cut_with_ellipsis("tests pass", 6), "tests\u{2026}");
        assert_eq!(bun_width::width(cut_with_ellipsis("tests pass", 6).as_str()), 6);
    }
}
