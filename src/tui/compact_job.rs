use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use serde_json::Value;
use tokio::task::JoinHandle;

use super::markdown::Theme;
use super::{compact_summary_item, context_history, local_command_messages, notifications, transcript_key, App, UiItem};
use crate::api::{ContentBlock, Message};
use crate::localcmd::LocalTurn;

pub(super) struct CompactJob {
    pub(super) started: Instant,
    handle: JoinHandle<Finished>,
    /// Set once the summary and its boundary are in the transcript: from then
    /// on the compaction is the conversation, and Esc lets it finish.
    committed: Arc<AtomicBool>,
}

struct Finished {
    result: anyhow::Result<Option<crate::compact::Compacted>>,
    failure: Option<String>,
    turn: LocalTurn,
}

fn unfinished_text(failure: Option<&str>) -> (String, bool) {
    match failure.and_then(crate::compact::skipped_text) {
        Some(text) => {
            let blocked = text.starts_with(crate::compact::BLOCKED);
            (text, blocked)
        }
        None => (crate::compact::failure_text(failure.unwrap_or_default()), false),
    }
}

const SAVED_IN: &str = "\nIf you need specific details from before compaction (like exact code snippets, error messages, or content you generated), read the full transcript at: ";

fn saved_in(summary: &str) -> Option<&str> {
    let at = summary.rfind(SAVED_IN)? + SAVED_IN.len();
    summary[at..].split('\n').next().filter(|path| !path.is_empty())
}

pub(super) fn boundary_lines(summary: &str, width: u16, theme: &Theme) -> Vec<Line<'static>> {
    let dim = theme.dim_style();
    let room = (width as usize).saturating_sub(2);
    let mut lines = vec![Line::default()];
    let title = format!("Conversation compacted ({} for the summary)", transcript_key());
    for (index, row) in super::misc_panels::wrap_ansi(&title, room, true).into_iter().enumerate() {
        let cell = if index == 0 { Span::styled("\u{2237}", dim) } else { Span::raw(" ") };
        lines.push(Line::from(vec![cell, Span::raw(" "), Span::styled(row, dim.add_modifier(Modifier::ITALIC))]));
    }
    if let Some(path) = saved_in(summary) {
        let text = format!("Earlier messages are saved in {}", super::home_tilde_path(path));
        for row in super::misc_panels::wrap_ansi(&text, room, true) {
            lines.push(Line::from(vec![Span::raw("  "), Span::styled(row, dim)]));
        }
    }
    lines.push(Line::default());
    lines
}

fn kept_start(items: &[UiItem], start: usize, command: usize, first_kept: Option<&Message>) -> usize {
    let Some(message) = first_kept.filter(|message| message.role == "assistant") else { return command };
    let text: String = message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let call = message.content.iter().find_map(|block| match block {
        ContentBlock::ToolUse { id, .. } => Some(id.as_str()),
        _ => None,
    });
    let window = &items[start..command];
    let by_text = (!text.trim().is_empty())
        .then(|| window.iter().rposition(|item| matches!(item, UiItem::Assistant { text: shown, .. } if shown.trim() == text.trim())))
        .flatten();
    let by_call = || call.and_then(|call| window.iter().rposition(|item| matches!(item, UiItem::Tool { id, .. } if id == call)));
    by_text.or_else(by_call).map_or(command, |index| start + index)
}

impl App {
    pub(super) fn start_compact(&mut self, _raw: &str, args: &str) {
        let done = format!("Compacted ({} to see full summary)", transcript_key());
        let tip = crate::tips::one_m_tip(crate::tips::model_setting(self.model_choice.as_deref()).as_deref())
            .map(|tip| format!("\n{tip}"))
            .unwrap_or_default();
        let opts = self.run_options();
        let command_uuid = uuid::Uuid::new_v4().to_string();
        let args = args.to_string();
        self.drop_prompt_suggestion();
        if let Ok(mut guard) = self.rt.session.lock() {
            if let Some(session) = guard.as_mut() {
                session.begin_interactive_compact(&command_uuid);
            }
        }
        let messages = self.messages.clone();
        let rt = self.rt.clone();
        let committed = Arc::new(AtomicBool::new(false));
        let commit = committed.clone();
        let handle = tokio::spawn(async move {
            let mut failure = None;
            let mut turn = crate::localcmd::compacted(&args);
            let styled = |text: &str| format!("\x1b[2m{}\x1b[22m", text.replace('\n', "\x1b[22m\n\x1b[2m"));
            turn.text = format!("{done}{tip}");
            turn.record_text = styled(&turn.text);
            let result = {
                let mut emit = |event: Value| {
                    if let Some(error) = event.get("compact_error").and_then(Value::as_str) {
                        failure = Some(error.to_string());
                    }
                };
                let mut between = |session: &mut crate::session::Session, display: Option<&str>| {
                    if let Some(display) = display {
                        turn.text = format!("{done}\n{display}{tip}");
                        turn.record_text = styled(&turn.text);
                    }
                    turn.prompt_id = session.record.prompt_id.clone();
                    turn.parent = session.record.last_uuid.clone();
                    session.record_compact_command(command_uuid.clone(), &turn.user_lines[0], &turn.record_text);
                    turn.command_user_uuid = Some(command_uuid.clone());
                    commit.store(true, Ordering::SeqCst);
                };
                crate::agent::compact_manual(&rt, &opts, &messages, &args, &mut emit, &mut between).await
            };
            Finished { result, failure, turn }
        });
        self.turn_gerund = self.pick_gerund();
        self.compact_job = Some(CompactJob { started: Instant::now(), handle, committed });
        self.repin();
    }

    pub(super) fn compacting(&self) -> bool {
        !self.streaming && self.compact_job.is_some()
    }

    pub(super) async fn reap_compact(&mut self) {
        if !self.compact_job.as_ref().is_some_and(|job| job.handle.is_finished()) {
            return;
        }
        let Some(job) = self.compact_job.take() else { return };
        super::frame_clock::changed();
        let Finished { result, failure, turn } = match job.handle.await {
            Ok(finished) => finished,
            Err(error) => Finished { result: Err(anyhow::anyhow!(error.to_string())), failure: None, turn: crate::localcmd::compacted("") },
        };
        match result {
            Ok(Some(compacted)) => {
                // The command's rows ride the next prompt's user turn.
                let mut command_rows = local_command_messages(&turn);
                let first_kept = (compacted.kept_rounds > 0).then(|| self.messages.get(compacted.kept_from).cloned()).flatten();
                self.messages = compacted.messages;
                *self.failed_announcements.lock().unwrap_or_else(|error| error.into_inner()) = None;
                self.cost += compacted.cost;
                self.context_pending = context_history::take_pending(&mut command_rows);
                self.last_context_tokens = None;
                if self.fullscreen {
                    let start = usize::from(matches!(self.items.first(), Some(UiItem::Banner)));
                    let command = self.items.iter().rposition(|item| matches!(item, UiItem::User(_))).unwrap_or(self.items.len()).max(start);
                    let at = kept_start(&self.items, start, command, first_kept.as_ref());
                    self.items.insert(at, compact_summary_item(&compacted.summary));
                    let moved = |index: usize| if index < at { index } else { index + 1 };
                    self.expanded_items = self.expanded_items.drain().map(moved).collect();
                    self.thought_for = self.thought_for.drain().map(|(index, ms)| (moved(index), ms)).collect();
                    self.active_assistant = self.active_assistant.map(moved);
                    self.thinking_began = self.thinking_began.map(|(index, began)| (moved(index), began));
                } else {
                    self.restart_classic_view(&compacted.summary, first_kept.as_ref());
                }
                self.items.push(UiItem::StyledResult(turn.record_text, true));
            }
            Ok(None) => {
                let (text, blocked) = unfinished_text(failure.as_deref());
                if blocked {
                    let note = notifications::Notification::text(
                        "compaction-blocked-by-hook",
                        "compaction blocked by PreCompact hook".to_string(),
                        Some(notifications::Tone::Warning),
                        notifications::Priority::Immediate,
                    );
                    self.notifications.add(note, Instant::now());
                } else if let Some(note) = crate::compact::error_notification(failure.as_deref().unwrap_or_default(), &self.session_id)
                    .as_ref()
                    .and_then(notifications::Notification::from_system)
                {
                    self.notifications.add(note, Instant::now());
                }
                self.items.push(UiItem::CommandResult(text));
            }
            Err(error) => {
                if let Some(note) = crate::compact::error_notification("", &self.session_id).as_ref().and_then(notifications::Notification::from_system) {
                    self.notifications.add(note, Instant::now());
                }
                self.items.push(UiItem::CommandResult(format!("Error during compaction: {error}")));
            }
        }
        self.repin();
    }

    fn restart_classic_view(&mut self, summary: &str, first_kept: Option<&Message>) {
        let start = usize::from(matches!(self.items.first(), Some(UiItem::Banner)));
        let command = self.items.iter().rposition(|item| matches!(item, UiItem::User(_))).unwrap_or(self.items.len()).max(start);
        let tail = kept_start(&self.items, start, command, first_kept);
        self.items.drain(start..tail);
        self.items.insert(start, compact_summary_item(summary));
        self.items.insert(start, UiItem::CompactBoundary(summary.to_string()));
        // Rows kept by index follow their items: the dropped ones go.
        let moved = |index: usize| match index {
            index if index < start => Some(index),
            index if index < tail => None,
            index => Some(index - (tail - start) + 2),
        };
        self.expanded_items = self.expanded_items.drain().filter_map(moved).collect();
        self.thought_for = self.thought_for.drain().filter_map(|(index, ms)| moved(index).map(|index| (index, ms))).collect();
        self.active_assistant = self.active_assistant.and_then(moved);
        self.thinking_began = self.thinking_began.and_then(|(index, began)| moved(index).map(|index| (index, began)));
    }

    /// Esc on a `/compact`. Before the summary is written the job stops and
    /// leaves the conversation as it was. Once written, stopping it would
    /// leave the transcript compacted under a conversation that is not, and
    /// the next message would go out on neither: the job finishes instead and
    /// `reap_compact` takes its result in.
    pub(super) fn cancel_compact(&mut self) {
        if self.compact_job.as_ref().is_some_and(|job| job.committed.load(Ordering::SeqCst)) {
            return;
        }
        let Some(job) = self.compact_job.take() else { return };
        job.handle.abort();
        if self.input.text.is_empty() && matches!(self.items.last(), Some(UiItem::User(_))) {
            if let Some(UiItem::User(command)) = self.items.pop() {
                self.set_prompt_text(command.text);
            }
        } else {
            self.items.push(UiItem::CommandResult(unfinished_text(Some("aborted")).0));
        }
        self.repin();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_compact_that_ends_without_a_summary_says_why() {
        assert_eq!(unfinished_text(Some("aborted")), ("Compaction canceled.".to_string(), false));
        let blocked = format!("skipped: {}: [hook]: no", crate::compact::BLOCKED);
        assert_eq!(unfinished_text(Some(&blocked)), (format!("{}: [hook]: no", crate::compact::BLOCKED), true));
        assert_eq!(unfinished_text(Some("exhausted")).0, "Compaction failed \u{b7} conversation could not be reduced below the context limit");
        assert_eq!(unfinished_text(None).0, "Error during compaction: unknown error");
    }

    fn text_of(line: &Line) -> String {
        line.spans.iter().map(|span| span.content.as_ref()).collect()
    }

    #[test]
    fn the_classic_boundary_names_the_summary_and_the_saved_transcript() {
        let theme = Theme::for_name("dark");
        let path = "/private/tmp/tuiaudit/hunt2/runs/compact2.cl.110x42/ref/cfg/projects/-private-tmp-tuiaudit-hunt2-runs-compact2-cl-110x42-ref-home-proj/54dde718-d3af-4574-925c-e7072c41e4d7.jsonl";
        let summary = format!("{}\n\nSummary:\nwork{SAVED_IN}{path}\nContinue the conversation.", crate::compact::LEAD);
        assert_eq!(saved_in(&summary), Some(path));
        let lines = boundary_lines(&summary, 110, &theme);
        let rows: Vec<String> = lines.iter().map(text_of).collect();
        assert_eq!(rows, [
            "".to_string(),
            format!("\u{2237} Conversation compacted ({} for the summary)", transcript_key()),
            format!("  Earlier messages are saved in {}", &path[..78]),
            format!("  {}", &path[78..]),
            "".to_string(),
        ]);
        assert_eq!(lines[1].spans[0].style, theme.dim_style());
        assert_eq!(lines[1].spans[2].style, theme.dim_style().add_modifier(Modifier::ITALIC));
        assert_eq!(lines[2].spans[1].style, theme.dim_style());
        assert_eq!(boundary_lines("Summary:\nwork", 110, &theme).len(), 3);
    }

    fn reply(text: &str) -> UiItem {
        UiItem::Assistant { text: text.into(), thinking: String::new(), streaming: false, header: String::new(), restored: false }
    }

    #[test]
    fn the_classic_view_resumes_at_the_first_kept_reply() {
        let items = vec![
            UiItem::Banner,
            UiItem::User("[[t1]] go".into()),
            reply("First answer. T1-END"),
            UiItem::User("[[t2]] go".into()),
            reply("Second answer. T2-END"),
            UiItem::User("/compact".into()),
        ];
        let kept = Message::assistant_blocks(vec![ContentBlock::text("Second answer. T2-END")]);
        assert_eq!(kept_start(&items, 1, 5, Some(&kept)), 4);
        assert_eq!(kept_start(&items, 1, 5, None), 5, "nothing kept");
        let call = Message::assistant_blocks(vec![ContentBlock::ToolUse { id: "t7".into(), name: "Read".into(), input: serde_json::json!({}) }]);
        assert_eq!(kept_start(&items, 1, 5, Some(&call)), 5, "a message no row shows");
    }
}
