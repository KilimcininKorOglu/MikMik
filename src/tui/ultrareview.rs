use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::{json, Value};
use tokio::task::JoinHandle;
use bun_width::StringWidth;

use super::{persist, App, UiItem};
use crate::api::ContentBlock;
use crate::tools::TaskInfo;
use crate::tui::markdown::Theme;
use crate::ultrareview::{self, Finished, Launch, Plan, Prepared};

#[derive(Default)]
pub(super) struct UrState {
    pending: Option<(String, JoinHandle<Prepared>)>,
    pub(super) dialog: Option<Dialog>,
    launching: Option<(String, bool, JoinHandle<Launch>)>,
    reviews: Vec<Watched>,
    queued: Vec<String>,
    pub(super) overage_confirmed: bool,
}

struct Watched {
    task_id: String,
    handle: JoinHandle<Finished>,
    progress: ultrareview::ProgressCell,
    stopper: ultrareview::Stopper,
}

pub(super) struct Dialog {
    plan: Box<Plan>,
    args: String,
    terms: bool,
    sel: usize,
    launching: bool,
}

impl Dialog {
    fn options(&self) -> Vec<(&'static str, &'static str, &'static str)> {
        const LAUNCH: &str = "launch in a cloud session";
        if self.plan.post_option.is_some() {
            vec![
                ("Run and only show findings here", "proceed", LAUNCH),
                ("Cancel", "cancel", ""),
                ("Run and post the findings to the PR as me", "proceed-post", LAUNCH),
            ]
        } else if self.terms {
            vec![("Yes", "proceed", LAUNCH), ("No", "cancel", "")]
        } else {
            vec![("Run ultrareview", "proceed", LAUNCH), ("Not now", "cancel", "")]
        }
    }
}

const COMMAND: &str = "ultrareview";

fn command_block(args: &str) -> String {
    format!(
        "<command-name>/{COMMAND}</command-name>\n            <command-message>{COMMAND}</command-message>\n            <command-args>{args}</command-args>\n"
    )
}

impl App {
    pub(super) fn ur_command(&mut self, args: &str) -> bool {
        if !ultrareview::available() {
            return false;
        }
        let cwd = self.cwd.clone();
        let owned = args.to_string();
        let session = self.session_id.clone();
        let confirmed = self.ur.overage_confirmed;
        let handle = tokio::spawn(async move { ultrareview::prepare(&cwd, &owned, &session, confirmed).await });
        self.ur.pending = Some((args.to_string(), handle));
        true
    }

    pub(super) fn ur_dialog_active(&self) -> bool {
        self.ur.dialog.is_some()
    }

    pub(super) async fn ur_service(&mut self) {
        if self.ur.pending.as_ref().is_some_and(|(_, handle)| handle.is_finished()) {
            let (args, handle) = self.ur.pending.take().unwrap();
            match handle.await {
                Ok(Prepared::Message(text)) => self.ur_local_result(&args, text),
                Ok(Prepared::Dialog(plan)) => {
                    let terms = config_flag_unset("hasSeenUltrareviewTerms");
                    let sel = match &plan.post_option {
                        Some(post) if post.prefer_post => 2,
                        _ => 0,
                    };
                    self.ur.dialog = Some(Dialog { plan, args, terms, sel, launching: false });
                    self.repin();
                }
                Err(error) => self.ur_local_result(&args, format!("Ultrareview failed: {error}")),
            }
        }
        if self.ur.launching.as_ref().is_some_and(|(_, _, handle)| handle.is_finished()) {
            let (args, confirm, handle) = self.ur.launching.take().unwrap();
            super::frame_clock::changed();
            self.ur.dialog = None;
            self.hint_at = std::time::Instant::now();
            match handle.await {
                Ok(Launch::Started { text, meta, review }) => {
                    if confirm {
                        self.ur.overage_confirmed = true;
                    }
                    let task_id = ultrareview::task_id();
                    let running = self.rt.task_started(TaskInfo {
                        task_id: task_id.clone(),
                        run_id: crate::tools::monitor::run_id(),
                        description: review.title.clone(),
                        task_type: "remote_agent".into(),
                        subagent_type: None,
                    });
                    let _ = running;
                    let watched = task_id.clone();
                    let (progress, stopper) = (review.progress(), review.stopper());
                    self.ur.reviews.push(Watched { task_id, handle: tokio::spawn(review.watch(watched)), progress, stopper });
                    self.ur_launch_turn(&args, text, Some(meta));
                }
                Ok(Launch::Failed(text)) => self.ur_launch_turn(&args, text, None),
                Err(error) => self.ur_local_result(&args, format!("Ultrareview failed: {error}")),
            }
        }
        let mut index = 0;
        while index < self.ur.reviews.len() {
            if !self.ur.reviews[index].handle.is_finished() {
                index += 1;
                continue;
            }
            let Watched { task_id, handle, .. } = self.ur.reviews.remove(index);
            self.rt.task_finished(&task_id);
            if let Ok(finished) = handle.await {
                self.items.push(UiItem::TaskDone { text: finished.summary.clone(), ok: finished.ok });
                self.ur.queued.push(finished.notification);
                self.ur.queued.extend(finished.follow_up);
                self.repin();
            }
        }
        if !self.ur.queued.is_empty() && self.ur_idle() {
            let note = self.ur.queued.remove(0);
            self.ur_notification_turn(note);
        }
    }

    pub(super) fn ur_rows(&self) -> Vec<(String, ultrareview::ProgressCell)> {
        self.ur.reviews.iter().map(|review| (review.task_id.clone(), review.progress.clone())).collect()
    }

    pub(super) fn ur_stop(&mut self, task_id: &str) -> bool {
        let Some(index) = self.ur.reviews.iter().position(|review| review.task_id == task_id) else { return false };
        let Watched { task_id, handle, stopper, .. } = self.ur.reviews.remove(index);
        handle.abort();
        self.rt.task_finished(&task_id);
        tokio::spawn(stopper.archive());
        self.items.push(UiItem::TaskNote(ultrareview::STOPPED_NOTICE.into()));
        self.ur.queued.push(format!("{}\n\n{}", ultrareview::STOPPED_NOTICE, ultrareview::STOPPED_META));
        self.repin();
        true
    }

    fn ur_idle(&self) -> bool {
        !self.streaming
            && self.agent.is_none()
            && self.context_jobs.is_empty()
            && self.context_queue.is_empty()
            && self.pending_submission.is_none()
            && !self.dialog_active()
            && self.terminal_setup.is_none()
    }

    fn ur_local_result(&mut self, args: &str, text: String) {
        let error = match self.rt.session.lock() {
            Ok(mut guard) => guard
                .as_mut()
                .and_then(|session| session.record_interactive_local(COMMAND, args, &text).err().map(|error| error.to_string())),
            Err(error) => Some(error.to_string()),
        };
        if let Some(error) = error {
            self.push_notice(format!("Could not record /ultrareview in the session transcript: {error}"));
        }
        self.items.push(UiItem::CommandResult(text));
        self.hint_at = std::time::Instant::now();
        self.repin();
    }

    fn ur_launch_turn(&mut self, args: &str, text: String, meta: Option<String>) {
        self.items.push(UiItem::CommandResult(text.clone()));
        let stdout = format!("<local-command-stdout>{text}</local-command-stdout>\n");
        self.context_pending.push(ContentBlock::text(command_block(args)));
        let blocks = match meta {
            Some(meta) => {
                self.context_pending.push(ContentBlock::text(stdout));
                vec![meta]
            }
            None => vec![stdout],
        };
        let echo = format!("/{COMMAND}{}", if args.is_empty() { String::new() } else { format!(" {args}") });
        self.submit_blocks(echo, blocks, super::SubmissionOrigin::Slash, None);
    }

    fn ur_notification_turn(&mut self, note: String) {
        if let Err(error) = self.recover_resume_before_model() {
            self.items.push(UiItem::Error(error.to_string()));
            return;
        }
        let include_attribution = !self.messages.iter().any(|message| message.role == "user") || self.resume_initial_reminders;
        self.resume_initial_reminders = false;
        let message = crate::prompt::user_message_blocks(
            None,
            vec![crate::tools::monitor::wrap_notification(&note)],
            &self.model,
            include_attribution,
            &[],
            &self.cwd,
        );
        persist(&self.rt, &message, crate::session::InteractiveMessageOrigin::Fork);
        self.messages.push(message);
        self.begin_turn();
        self.repin();
        self.spawn_agent(None);
    }

    pub(super) fn ur_key(&mut self, key: KeyEvent) -> bool {
        let Some(dialog) = self.ur.dialog.as_mut() else { return false };
        if dialog.launching {
            if key.code == KeyCode::Esc {
                self.ur_cancel();
            }
            return true;
        }
        let count = dialog.options().len();
        match super::panel::select_code(key.code) {
            KeyCode::Up | KeyCode::Char('k') => dialog.sel = dialog.sel.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => dialog.sel = (dialog.sel + 1).min(count - 1),
            KeyCode::Char(digit @ '1'..='9') => {
                let index = digit as usize - '1' as usize;
                if index < count {
                    dialog.sel = index;
                    self.ur_choose();
                }
            }
            KeyCode::Enter => self.ur_choose(),
            KeyCode::Esc => self.ur_cancel(),
            _ => {}
        }
        true
    }

    fn ur_choose(&mut self) {
        let Some(dialog) = self.ur.dialog.as_mut() else { return };
        let value = dialog.options()[dialog.sel].1;
        if value == "cancel" {
            self.ur_cancel();
            return;
        }
        if dialog.terms {
            crate::config::set_global_path(&["hasSeenUltrareviewTerms"], Some(json!(true)));
        }
        dialog.launching = true;
        // The dialog keeps drawing its plan while the launch runs.
        let plan = (*dialog.plan).clone();
        let confirm = plan.needs_confirm;
        let args = dialog.args.clone();
        let post = value == "proceed-post";
        self.ur.launching = Some((args, confirm, tokio::spawn(ultrareview::launch_plan(plan, post))));
        self.repin();
    }

    fn ur_cancel(&mut self) {
        let Some(dialog) = self.ur.dialog.take() else { return };
        if let Some((_, _, handle)) = self.ur.launching.take() {
            handle.abort();
        }
        self.ur_local_result(&dialog.args, "Ultrareview cancelled.".into());
    }

    pub(super) fn ur_dialog_lines(&self, width: usize) -> Option<Vec<Line<'static>>> {
        let dialog = self.ur.dialog.as_ref()?;
        Some(dialog_lines(dialog, width, &self.theme, self.tick as u64))
    }
}

fn config_flag_unset(key: &str) -> bool {
    crate::config::read_global_root().get(key).and_then(Value::as_bool) != Some(true)
}

fn dialog_lines(dialog: &Dialog, width: usize, theme: &Theme, tick: u64) -> Vec<Line<'static>> {
    let accent = Style::default().fg(theme.suggestion);
    let dim = theme.dim_style();
    // Rows sit two columns in and run to the terminal's edge.
    let inner = width.saturating_sub(2).max(1);
    let mut out = vec![
        Line::from(Span::styled("\u{2500}".repeat(width.max(1)), accent)),
        Line::from(vec![Span::raw("  "), Span::styled("Run ultrareview in the cloud?", accent.add_modifier(Modifier::BOLD))]),
    ];
    for row in crate::tui::panel::wrap_under(&dialog.plan.subtitle, inner) {
        out.push(Line::from(vec![Span::raw("  "), Span::styled(row, dim)]));
    }
    out.push(Line::default());
    let mut body = dialog.plan.lines();
    if dialog.terms {
        body.push(format!("More information: {}", Plan::more_info_url()));
    }
    for text in body.iter().flat_map(|text| text.split('\n')) {
        for row in crate::tui::panel::wrap_under(text, inner) {
            out.push(Line::from(vec![Span::raw("  "), Span::styled(row, dim)]));
        }
    }
    if dialog.terms {
        out.push(Line::default());
        out.push(Line::from(vec![Span::raw("  "), Span::raw("Proceed?")]));
    }
    out.push(Line::default());
    if dialog.launching {
        const FRAMES: [&str; 6] = ["\u{b7}", "\u{2722}", "\u{2733}", "\u{2736}", "\u{273b}", "\u{273d}"];
        let frame = FRAMES[(tick / 2) as usize % FRAMES.len()];
        out.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(frame.to_string(), dim),
            Span::raw(" "),
            Span::styled("Launching", dim),
        ]));
        return out;
    }
    let options = dialog.options();
    let label_width = options.iter().map(|(label, _, _)| label.width()).max().unwrap_or(0);
    for (index, (label, _, description)) in options.iter().enumerate() {
        let focused = index == dialog.sel;
        out.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(if focused { "\u{276f}" } else { " " }, if focused { accent } else { Style::default() }),
            Span::raw(" "),
            Span::styled(format!("{}.", index + 1), dim),
            Span::raw(" "),
            Span::styled(label.to_string(), if focused { accent } else { Style::default() }),
            Span::raw(" ".repeat(label_width - label.width() + 2)),
            Span::styled(description.to_string(), dim),
        ]));
    }
    out.push(Line::default());
    out.push(Line::from(vec![
        Span::raw("  "),
        Span::styled(crate::keybindings::confirm_guide(), dim.add_modifier(Modifier::ITALIC)),
    ]));
    out
}

pub(super) fn item_lines(item: &UiItem, width: u16, theme: &Theme, lines: &mut Vec<Line<'static>>) {
    let UiItem::TaskDone { text, ok } = item else { return };
    lines.push(Line::from(""));
    let colour = if *ok { theme.success } else { theme.error };
    let mut first = true;
    for row in crate::tui::panel::wrap_under(text, (width as usize).saturating_sub(2).max(1)) {
        let gutter = if first { Span::styled("\u{23fa}", Style::default().fg(colour)) } else { Span::raw(" ") };
        first = false;
        lines.push(Line::from(vec![gutter, Span::raw(" "), Span::raw(row)]));
    }
}
