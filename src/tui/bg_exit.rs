use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::App;
use crate::tui::markdown::Theme;

const DETAIL_WIDTH: usize = 50;

pub(super) const CANT_MOVE: &str = "This session can't move to the background now.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Item {
    pub label: String,
    pub detail: String,
}

pub(super) fn task_item(task_type: &str, monitor: bool, description: &str) -> Option<Item> {
    let label = match task_type {
        "remote_agent" | "dream" | "post_turn_memory" => return None,
        _ if monitor => "monitor",
        "local_agent" => "subagent",
        "local_workflow" => "workflow",
        "local_bash" => "shell",
        "monitor_mcp" | "monitor_ws" => "monitor",
        "mcp_task" => "MCP task",
        "in_process_teammate" => "teammate",
        "auto_mode_scan" => "auto-mode scan",
        other => other,
    };
    Some(Item { label: label.to_string(), detail: crate::scheduled_firing::first_line_width(description, DETAIL_WIDTH) })
}

pub(super) fn skipped_at_exit(stops_on_exit: bool, monitor: bool, gate: bool) -> bool {
    stops_on_exit && (!monitor || gate)
}

pub(super) fn cron_item(job: &crate::tools::cron::Job, now_ms: i64) -> Item {
    let when = crate::scheduled_firing::session_cron_when(
        &crate::tools::cron::describe(&job.cron),
        (!job.recurring).then_some(job.next_fire_at),
        now_ms,
        false,
    );
    Item { label: "scheduled task".to_string(), detail: crate::scheduled_firing::session_cron_summary_detail(&when, &job.prompt) }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Choice {
    Exit,
    Background,
    Stay,
}

pub(super) struct BgExit {
    items: Vec<Item>,
    can_background: bool,
    refusal: Option<String>,
    pub sel: usize,
}

impl BgExit {
    pub fn new(items: Vec<Item>, can_background: bool) -> Self {
        BgExit { items, can_background, refusal: None, sel: 0 }
    }

    fn options(&self) -> Vec<(&'static str, Choice)> {
        let mut options = vec![("Exit and stop tasks", Choice::Exit)];
        if self.can_background {
            options.push(("Move to background and exit", Choice::Background));
        }
        options.push(("Stay", Choice::Stay));
        options
    }

    pub fn move_by(&mut self, delta: isize) {
        let count = self.options().len() as isize;
        self.sel = (self.sel as isize + delta).rem_euclid(count) as usize;
    }

    pub fn pick_number(&mut self, number: usize) -> bool {
        if (1..=self.options().len()).contains(&number) {
            self.sel = number - 1;
            true
        } else {
            false
        }
    }

    pub fn choice(&self) -> Choice {
        self.options().get(self.sel).map_or(Choice::Stay, |(_, choice)| *choice)
    }

    pub fn refuse(&mut self, reason: &str) {
        self.can_background = false;
        self.refusal = Some(reason.to_string());
        self.sel = self.options().len() - 1;
    }

    fn shown(&self, columns: usize, rows: usize, fullscreen: bool) -> usize {
        let height = if fullscreen { rows } else { rows / 2 };
        let refusal = self.refusal.as_ref().map_or(0, |text| text.chars().count().div_ceil(columns.saturating_sub(10).max(1)) + 1);
        let chrome = if self.can_background { 13 } else { 12 } + refusal;
        height.saturating_sub(chrome).max(1)
    }

    pub fn lines(&self, width: usize, rows: usize, fullscreen: bool, theme: &Theme) -> Vec<Line<'static>> {
        let accent = Style::default().fg(theme.suggestion);
        let dim = theme.dim_style();
        let mut out = vec![
            Line::from(Span::styled("\u{2500}".repeat(width.max(1)), accent)),
            Line::from(vec![Span::raw("  "), Span::styled("Background work is running", accent.add_modifier(Modifier::BOLD))]),
            Line::from(vec![Span::raw("  "), Span::styled("The following will stop when you exit:", dim)]),
            Line::default(),
        ];
        let shown = self.shown(width, rows, fullscreen).min(self.items.len());
        for item in &self.items[..shown] {
            let mut spans = vec![Span::raw("  "), Span::styled(item.label.clone(), Style::default().add_modifier(Modifier::BOLD))];
            if !item.detail.is_empty() {
                spans.push(Span::styled(format!(" \u{b7} {}", item.detail), dim));
            }
            out.push(Line::from(spans));
        }
        let hidden = self.items.len() - shown;
        if hidden > 0 {
            out.push(Line::from(vec![Span::raw("  "), Span::styled(format!("\u{2026} +{hidden} {}", if hidden == 1 { "item" } else { "items" }), dim)]));
        }
        out.push(Line::default());
        if let Some(refusal) = &self.refusal {
            let error = Style::default().fg(theme.error);
            for (index, row) in crate::tui::panel::wrap_under(refusal, width.saturating_sub(6).max(1)).into_iter().enumerate() {
                let icon = if index == 0 { "\u{2718} " } else { "  " };
                out.push(Line::from(vec![Span::raw("  "), Span::styled(icon, error), Span::styled(row, error)]));
            }
            out.push(Line::default());
        }
        for (index, (label, _)) in self.options().into_iter().enumerate() {
            let focused = index == self.sel;
            out.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(if focused { "\u{276f}" } else { " " }, if focused { accent } else { Style::default() }),
                Span::raw(" "),
                Span::styled(format!("{}.", index + 1), dim),
                Span::raw(" "),
                Span::styled(label, if focused { accent } else { Style::default() }),
            ]));
        }
        out.push(Line::default());
        out.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(crate::keybindings::confirm_guide(), dim.add_modifier(Modifier::ITALIC)),
        ]));
        out
    }
}

impl App {
    fn bg_exit_items(&self) -> Vec<Item> {
        let mut items: Vec<Item> = self.rt.running_tasks()
            .into_iter()
            .filter(|task| !self.rt.observers.is_observer_agent(Some(&task.task_id)))
            .filter_map(|task| {
                let monitor = task.task_type == "local_bash" && crate::tools::monitor_stop::shell_command(&task.task_id).is_some();
                let stops_on_exit = crate::plugin_monitors::stops_on_exit(&task.task_id);
                if skipped_at_exit(stops_on_exit, monitor, crate::flags::on("tengu_mossy_dijkstra")) {
                    return None;
                }
                task_item(&task.task_type, monitor, &task.description)
            })
            .collect();
        if let Some(fork) = &self.fork {
            items.extend(task_item("local_agent", false, &fork.label));
        }
        let now_ms = crate::transcript::now_millis() as i64;
        let crons = self.rt.crons.lock().unwrap_or_else(|error| error.into_inner());
        items.extend(crons.iter().filter(|job| !job.durable).map(|job| cron_item(job, now_ms)));
        items
    }

    fn can_move_to_background(&self) -> bool {
        !super::background::agent_view_disabled()
            && !self.remote_attached()
            && self.background.is_none()
            && self.rt.session_persistence
            && !crate::env_registry::env_bool("CLAUDE_DISABLE_ADOPT")
            && self.background_intent("").is_some()
    }

    pub(super) fn open_bg_exit(&mut self) -> bool {
        let items = self.bg_exit_items();
        if items.is_empty() {
            return false;
        }
        self.bg_exit = Some(BgExit::new(items, self.can_move_to_background()));
        self.repin();
        true
    }

    pub(super) fn bg_exit_key(&mut self, key: KeyEvent) {
        let action = crate::keybindings::action(&key, &["Select"]);
        let Some(dialog) = self.bg_exit.as_mut() else { return };
        match super::panel::select_code(key.code) {
            _ if action.as_deref() == Some("select:previous") => dialog.move_by(-1),
            _ if action.as_deref() == Some("select:next") => dialog.move_by(1),
            KeyCode::Tab => dialog.move_by(1),
            KeyCode::Char(digit @ '1'..='9') => {
                dialog.pick_number(digit as usize - '0' as usize);
            }
            _ if action.as_deref() == Some("select:cancel") => self.bg_exit_choose(Choice::Stay),
            _ if action.as_deref() == Some("select:accept") => {
                let choice = dialog.choice();
                self.bg_exit_choose(choice);
            }
            _ => {}
        }
    }

    fn bg_exit_choose(&mut self, choice: Choice) {
        match choice {
            Choice::Stay => {
                self.bg_exit = None;
                self.repin();
            }
            Choice::Exit => {
                self.bg_exit = None;
                let responding = self.text_streaming();
                crate::tools::cron::stop_session_tasks_at_exit(&self.rt, responding);
                self.quit_from_prompt();
            }
            Choice::Background if self.can_move_to_background() => {
                self.bg_exit = None;
                self.background_command("/background", "/background", "");
            }
            Choice::Background => {
                if let Some(dialog) = self.bg_exit.as_mut() {
                    dialog.refuse(CANT_MOVE);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: &[Line<'static>]) -> Vec<String> {
        lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect()
    }

    #[test]
    fn a_plugin_monitor_stops_with_the_session_without_asking() {
        assert!(skipped_at_exit(true, true, true));
        assert!(!skipped_at_exit(true, true, false));
        assert!(!skipped_at_exit(false, true, true));
    }

    #[test]
    fn exit_list_names_each_kind_and_skips_work_that_outlives_the_session() {
        assert_eq!(task_item("local_bash", false, "npm run dev").unwrap(), Item { label: "shell".into(), detail: "npm run dev".into() });
        assert_eq!(task_item("local_bash", true, "watch logs").unwrap().label, "monitor");
        assert_eq!(task_item("local_agent", false, "Review\nmore").unwrap(), Item { label: "subagent".into(), detail: "Review\u{2026}".into() });
        assert_eq!(task_item("mcp_task", false, "x").unwrap().label, "MCP task");
        assert!(task_item("remote_agent", false, "ultrareview").is_none());
        assert_eq!(task_item("local_workflow", false, &"w".repeat(80)).unwrap().detail.chars().count(), 50);
    }

    #[test]
    fn the_dialog_lists_work_offers_three_choices_and_folds_what_does_not_fit() {
        let items: Vec<Item> = (0..20).map(|index| Item { label: "shell".into(), detail: format!("job {index}") }).collect();
        let dialog = BgExit::new(items, true);
        let rows = text(&dialog.lines(80, 40, false, &Theme::default()));
        assert_eq!(rows[1], "  Background work is running");
        assert_eq!(rows[2], "  The following will stop when you exit:");
        assert_eq!(rows[4], "  shell \u{b7} job 0");
        assert_eq!(rows[10], "  shell \u{b7} job 6");
        assert_eq!(rows[11], "  \u{2026} +13 items");
        assert_eq!(rows[13], "  \u{276f} 1. Exit and stop tasks");
        assert_eq!(rows[14], "    2. Move to background and exit");
        assert_eq!(rows[15], "    3. Stay");
        assert_eq!(dialog.choice(), Choice::Exit);
    }

    #[test]
    fn a_refused_move_drops_the_option_and_focuses_stay() {
        let mut dialog = BgExit::new(vec![Item { label: "subagent".into(), detail: "a".into() }], true);
        dialog.sel = 1;
        assert_eq!(dialog.choice(), Choice::Background);
        dialog.refuse(CANT_MOVE);
        assert_eq!(dialog.choice(), Choice::Stay);
        let rows = text(&dialog.lines(80, 40, true, &Theme::default()));
        assert!(rows.contains(&format!("  \u{2718} {CANT_MOVE}")));
        assert!(!rows.iter().any(|row| row.contains("Move to background")));
        assert!(!dialog.pick_number(3));
        assert!(dialog.pick_number(1));
        assert_eq!(dialog.choice(), Choice::Exit);
    }
}
