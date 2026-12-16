use std::collections::HashMap;
use std::io::IsTerminal;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;

use super::markdown::{ContextPalette, Theme};
use super::{fold, fold_call, fold_hint, wrap_styled, UiItem};

const STANDALONE: [&str; 4] = ["SendUserMessage", "Brief", "SendUserFile", "Artifact"];

const NO_CONTENT: &str = "(no content)";

#[derive(Default)]
pub(super) struct Summary {
    calls: fold::FoldAcc,
    edits: usize,
    added: usize,
    removed: usize,
    agents: usize,
    agent_descriptions: Vec<String>,
    agents_unsettled: bool,
    other: usize,
    errored: bool,
    live: bool,
    hint: Option<String>,
}

pub(super) struct Plan {
    hidden: Vec<bool>,
    summaries: HashMap<usize, Summary>,
    hidden_counts: HashMap<usize, usize>,
}

impl Plan {
    pub(super) fn hides(&self, index: usize) -> bool {
        self.hidden.get(index).copied().unwrap_or(false)
    }

    pub(super) fn summary(&self, index: usize) -> Option<&Summary> {
        self.summaries.get(&index)
    }

    pub(super) fn hidden_count(&self, index: usize) -> usize {
        self.hidden_counts.get(&index).copied().unwrap_or(0)
    }
}

fn reply_text(text: &str) -> bool {
    !text.trim().is_empty() && text.trim() != NO_CONTENT
}

fn attachment(item: &UiItem) -> bool {
    matches!(item, UiItem::HookNote(_) | UiItem::PreToolNote { .. } | UiItem::HookOutcome { .. } | UiItem::PromptAttachment(_))
}

fn edit_lines(name: &str, input: &Value) -> Option<(usize, usize)> {
    let lines = |key: &str, input: &Value| {
        input.get(key).and_then(Value::as_str).filter(|text| !text.is_empty()).map_or(0, |text| text.matches('\n').count() + 1)
    };
    match name {
        "Edit" | "MultiEdit" => Some(match input.get("edits").and_then(Value::as_array) {
            Some(edits) => edits.iter().fold((0, 0), |(added, removed), edit| {
                (added + lines("new_string", edit), removed + lines("old_string", edit))
            }),
            None => (lines("new_string", input), lines("old_string", input)),
        }),
        "Write" => Some((lines("content", input), 0)),
        "NotebookEdit" => Some((lines("new_source", input), 0)),
        _ => None,
    }
}

pub(super) fn plan(items: &[UiItem], loading: bool, cwd: &std::path::Path) -> Plan {
    let mut plan = Plan { hidden: vec![false; items.len()], summaries: HashMap::new(), hidden_counts: HashMap::new() };
    let starts: Vec<usize> = items.iter().enumerate().filter(|(_, item)| matches!(item, UiItem::User(_))).map(|(index, _)| index).collect();
    for (turn, &prompt) in starts.iter().enumerate() {
        let end = starts.get(turn + 1).copied().unwrap_or(items.len());
        fold_turn(items, prompt + 1, end, loading && end == items.len(), cwd, &mut plan);
    }
    plan
}

fn fold_turn(items: &[UiItem], start: usize, end: usize, loading: bool, cwd: &std::path::Path, plan: &mut Plan) {
    let range = start..end;
    // A running turn whose reply already finished (its Stop hooks still
    // run) folds as a finished one.
    let live = loading
        && !items[range.clone()]
            .iter()
            .rev()
            .find(|item| match item {
                UiItem::Assistant { text, .. } => !text.trim().is_empty(),
                UiItem::User(_) | UiItem::Tool { .. } => true,
                _ => false,
            })
            .is_some_and(|item| matches!(item, UiItem::Assistant { text, streaming: false, .. } if reply_text(text)));
    let has_tools = items[range.clone()].iter().any(|item| matches!(item, UiItem::Tool { .. }));
    let reply = if live {
        None
    } else {
        range.clone().rev().find(|&index| matches!(&items[index], UiItem::Assistant { text, .. } if reply_text(text)))
    };
    let mut standalone = Vec::new();
    if !live {
        let mut seen: Vec<&str> = Vec::new();
        for index in range.clone().rev() {
            if let UiItem::Tool { name, .. } = &items[index] {
                if seen.contains(&name.as_str()) {
                    continue;
                }
                seen.push(name);
                if STANDALONE.contains(&name.as_str()) {
                    standalone.push(index);
                }
            }
        }
    }
    let mut summary: Option<(usize, Summary)> = None;
    let mut hidden_messages = 0usize;
    let mut in_fold_run = false;
    for index in range {
        let item = &items[index];
        if Some(index) == reply || standalone.contains(&index) {
            in_fold_run = false;
            continue;
        }
        match item {
            UiItem::Tool { name, input, done, is_error, result_json, .. } => {
                let (_, summary) = summary.get_or_insert_with(|| (index, Summary { live, ..Summary::default() }));
                summary.errored |= *is_error;
                if let Some(hint) = fold_hint(name, input, cwd) {
                    summary.hint = Some(hint);
                }
                match fold_call(name, input, true) {
                    Some(call) => {
                        summary.calls.push(call);
                        if !in_fold_run {
                            hidden_messages += 1;
                        }
                        in_fold_run = true;
                    }
                    None => {
                        in_fold_run = false;
                        hidden_messages += 1 + usize::from(*done);
                        if matches!(name.as_str(), "Agent" | "Task") {
                            summary.agents += 1;
                            if let Some(description) = input.get("description").and_then(Value::as_str) {
                                let description: String = description.split_whitespace().collect::<Vec<_>>().join(" ");
                                if !description.is_empty() {
                                    summary.agent_descriptions.push(description.chars().take(300).collect());
                                }
                            }
                            let launched = result_json.as_ref().and_then(|value| value.get("status")).and_then(Value::as_str)
                                .is_some_and(|status| matches!(status, "async_launched" | "remote_launched" | "teammate_spawned"));
                            summary.agents_unsettled |= *is_error || !*done || launched;
                        } else if let Some((added, removed)) = edit_lines(name, input) {
                            summary.edits += 1;
                            summary.added += added;
                            summary.removed += removed;
                        } else {
                            summary.other += 1;
                        }
                    }
                }
                plan.hidden[index] = true;
            }
            UiItem::Assistant { text, streaming, .. } => {
                // While a turn with steps runs, its streamed text waits for
                // the fold (`focusFoldHoldsPreview`).
                if live && *streaming && !has_tools {
                    continue;
                }
                in_fold_run = false;
                if reply_text(text) {
                    hidden_messages += 1;
                }
                plan.hidden[index] = true;
            }
            item if attachment(item) => plan.hidden[index] = true,
            _ => in_fold_run = false,
        }
    }
    if let Some((at, summary)) = summary {
        hidden_messages = hidden_messages.saturating_sub(1);
        plan.hidden[at] = false;
        plan.summaries.insert(at, summary);
    }
    if !live && hidden_messages > 0 {
        if let Some(done) = (start..end).rev().find(|&index| matches!(items[index], UiItem::TurnDone { .. })) {
            plan.hidden_counts.insert(done, hidden_messages);
        }
    }
}

pub(super) fn diff_word_colors(theme: &Theme) -> (Color, Color) {
    let truecolor = !crate::bg_rv::background_session()
        && crate::daemon_client::claude_color_level(std::io::stdout().is_terminal()) >= 3;
    let rgb = |(r, g, b): (u8, u8, u8)| if truecolor { Color::Rgb(r, g, b) } else { super::markdown::color(r, g, b) };
    match theme.context_palette {
        ContextPalette::Dark => (rgb((56, 166, 96)), rgb((179, 89, 107))),
        ContextPalette::Light => (rgb((47, 157, 68)), rgb((209, 69, 75))),
        ContextPalette::DarkDaltonized => (rgb((0, 119, 179)), rgb((179, 0, 0))),
        ContextPalette::LightDaltonized => (rgb((51, 102, 204)), rgb((153, 51, 51))),
        ContextPalette::DarkAnsi | ContextPalette::LightAnsi => (Color::LightGreen, Color::LightRed),
    }
}

pub(super) fn summary_lines(summary: &Summary, blink: bool, theme: &Theme, width: usize) -> Vec<Line<'static>> {
    let active = summary.live;
    let dim = theme.dim_style();
    let text = if active { Style::default() } else { dim };
    let bold = if active { text.add_modifier(Modifier::BOLD) } else { Style::default().fg(theme.dim).add_modifier(Modifier::BOLD) };
    let mut spans = Vec::new();
    if active && summary.errored {
        spans.push(Span::styled("⏺", Style::default().fg(theme.error)));
        spans.push(Span::raw(" "));
    } else if active {
        spans.push(Span::styled(if blink { "⏺" } else { " " }, dim));
        spans.push(Span::raw(" "));
    } else {
        spans.push(Span::raw("  "));
    }
    let mut clauses: Vec<Vec<Span<'static>>> = Vec::new();
    let tense = |done: &'static str, running: &'static str| if active { running } else { done };
    let counted = |verb: &str, count: usize, one: &str, many: &str| {
        vec![
            Span::styled(format!("{verb} "), text),
            Span::styled(count.to_string(), bold),
            Span::styled(format!(" {}", if count == 1 { one } else { many }), text),
        ]
    };
    if summary.edits > 0 {
        let mut clause = counted(tense("edited", "editing"), summary.edits, "file", "files");
        clause.push(Span::styled(" ", text));
        let (added, removed) = diff_word_colors(theme);
        if summary.added > 0 {
            clause.push(Span::styled(format!("+{}", summary.added), text.fg(added)));
        }
        if summary.added > 0 && summary.removed > 0 {
            clause.push(Span::styled(" ", text));
        }
        if summary.removed > 0 {
            clause.push(Span::styled(format!("-{}", summary.removed), text.fg(removed)));
        }
        clauses.push(clause);
    }
    let calls = &summary.calls;
    if calls.search() > 0 {
        clauses.push(counted(tense("searched for", "searching for"), calls.search(), "pattern", "patterns"));
    }
    if calls.read() > 0 {
        clauses.push(counted(tense("read", "reading"), calls.read(), "file", "files"));
    }
    if calls.list() > 0 {
        clauses.push(counted(tense("listed", "listing"), calls.list(), "directory", "directories"));
    }
    if calls.mcp() > 0 {
        let mut clause = vec![Span::styled(format!("{} {}", tense("called", "calling"), calls.mcp_label()), text)];
        if calls.mcp() > 1 {
            clause.push(Span::styled(" ", text));
            clause.push(Span::styled(calls.mcp().to_string(), bold));
            clause.push(Span::styled(" times", text));
        }
        clauses.push(clause);
    }
    let mut agent_phrase: Option<(usize, String)> = None;
    if summary.agents > 0 {
        let description = (summary.agents == 1 && !summary.agents_unsettled).then(|| summary.agent_descriptions.first()).flatten();
        let phrase = description.and_then(|description| {
            if active { super::verbs::running_description(description) } else { super::verbs::done_description(description) }
        });
        match (description, phrase) {
            (_, Some(phrase)) => agent_phrase = Some((clauses.len(), phrase)),
            (Some(description), None) => clauses.push(vec![
                Span::styled(format!("{} agent · ", tense("ran", "running")), text),
                Span::styled(description.clone(), bold),
            ]),
            (None, None) => clauses.push(counted(tense("ran", "running"), summary.agents, "agent", "agents")),
        }
    }
    if summary.other > 0 {
        clauses.push(counted(tense("called", "calling"), summary.other, "tool", "tools"));
    }
    if calls.shell() > 0 {
        clauses.push(counted(tense("ran", "running"), calls.shell(), "shell command", "shell commands"));
    }
    if let Some((at, phrase)) = agent_phrase {
        let keeps_case = at == 0 || phrase.split_whitespace().next().is_some_and(|word| word.chars().skip(1).any(char::is_uppercase));
        let phrase = if keeps_case {
            phrase
        } else {
            let mut chars = phrase.chars();
            chars.next().map(|first| first.to_lowercase().collect::<String>() + chars.as_str()).unwrap_or_default()
        };
        clauses.insert(at, vec![Span::styled(phrase, bold)]);
    }
    for (index, mut clause) in clauses.into_iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled(", ", text));
        } else if let Some(first) = clause.first_mut().filter(|span| span.style != bold) {
            let mut chars = first.content.chars();
            let capitalized = chars.next().map(|c| c.to_uppercase().collect::<String>() + chars.as_str()).unwrap_or_default();
            first.content = capitalized.into();
        }
        spans.extend(clause);
    }
    if active {
        spans.push(Span::styled("…", text));
    }
    let mut lines = wrap_styled(spans, width, width.saturating_sub(2), "", "  ", theme);
    if let Some(last) = lines.last_mut().filter(|line| line.width() < width) {
        last.spans.push(Span::styled(" ", text));
    }
    if let Some(hint) = summary.hint.as_deref().filter(|_| active) {
        for (index, row) in hint.split('\n').enumerate() {
            lines.extend(wrap_styled(
                vec![Span::styled(row.to_string(), dim)],
                width.saturating_sub(5),
                width.saturating_sub(5),
                if index == 0 { "  ⎿  " } else { "     " },
                "     ",
                theme,
            ));
        }
    }
    lines
}

pub(super) fn hidden_note(count: usize, after_duration: bool) -> String {
    format!(
        "{}{count} {} hidden (/focus to show)",
        if after_duration { " · " } else { "" },
        if count == 1 { "message" } else { "messages" }
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Instant;

    fn tool(name: &str, input: Value) -> UiItem {
        UiItem::Tool {
            id: name.into(),
            name: name.into(),
            input,
            result: Some("ok".into()),
            result_json: None,
            is_error: false,
            rejected: false,
            summary: None,
            subagent: String::new(),
            done: true,
            expanded: false,
            blink_at: Instant::now(),
            running_at: None,
            post_hooks: 0,
            ran: None,
            denial: None,
        }
    }

    fn reply(text: &str) -> UiItem {
        UiItem::Assistant { text: text.into(), thinking: String::new(), streaming: false, header: String::new(), restored: false }
    }

    fn turn() -> Vec<UiItem> {
        vec![
            UiItem::User("fix it".into()),
            reply("Looking."),
            tool("Read", json!({"file_path": "/a.rs"})),
            tool("Grep", json!({"pattern": "x"})),
            tool("Edit", json!({"file_path": "/a.rs", "old_string": "a", "new_string": "b\nc"})),
            reply("Done."),
            UiItem::TurnDone { seconds: 3, verb: "Baked", time: None },
        ]
    }

    #[test]
    fn a_finished_turn_keeps_its_prompt_summary_and_reply() {
        let items = turn();
        let plan = plan(&items, false, std::path::Path::new("/"));
        let shown: Vec<usize> = (0..items.len()).filter(|&index| !plan.hides(index)).collect();
        assert_eq!(shown, [0, 2, 5, 6]);
        let summary = plan.summary(2).expect("summary where the first step was");
        assert_eq!((summary.calls.read(), summary.calls.search(), summary.edits, summary.added, summary.removed), (1, 1, 1, 2, 1));
        assert_eq!(plan.hidden_count(6), 3);
    }

    #[test]
    fn a_running_turn_folds_everything_and_counts_nothing() {
        let mut items = turn();
        items.truncate(5);
        let plan = plan(&items, true, std::path::Path::new("/"));
        assert!(plan.summary(2).is_some_and(|summary| summary.live));
        assert!(plan.hides(1));
        assert_eq!(plan.hidden_count(4), 0);
    }

    #[test]
    fn summary_reads_as_one_sentence() {
        let items = turn();
        let plan = plan(&items, false, std::path::Path::new("/"));
        let lines = summary_lines(plan.summary(2).unwrap(), true, &Theme::default(), 80);
        let text: String = lines[0].spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(text, "  Edited 1 file +2 -1, searched for 1 pattern, read 1 file ");
        assert_eq!(hidden_note(1, true), " · 1 message hidden (/focus to show)");
    }
}
