use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use serde_json::json;
use std::time::Instant;

use super::{wrap_reply_line, App, UiItem};
use crate::api::ContentBlock;
use crate::away_summary::{command_answer, recappable, Ask, Fork, Transcript, CANCELLED, NOTHING, PROMPT};
use crate::skills::debug_log_line;
use crate::tui::markdown::Theme;

impl App {
    pub(super) async fn service_away_summary(&mut self) {
        let now = Instant::now();
        let able = !self.remote_attached();
        let loading = self.agent.is_some();
        let blurred = self.terminal_blurred;
        let messages = self.messages.len();
        let rt = &self.rt;
        self.away.update(able, loading, blurred, now, || {
            let ttl = if crate::api::cache_ttl_1h(true, rt.api.cache_1h_eligible()) { 3_600_000 } else { 300_000 };
            (messages, ttl)
        });
        if let Some(text) = self.away.reap().await {
            self.push_recap(text);
        }
        if let Some((args, fork)) = self.away.reap_command().await {
            let (text, failed) = command_answer(fork);
            self.finish_recap_command(&args, text, failed);
        }
        if let Some(ask) = self.away.due(now) {
            self.ask_recap(ask, now);
        }
        if let Some(at) = self.away.next_due() {
            super::frame_clock::pass_at(at);
        }
    }

    pub(super) fn local_command_running(&self) -> bool {
        self.terminal_setup.is_some() || self.away.command_running() || self.shell.running() || self.compact_job.is_some()
    }

    fn ask_recap(&mut self, ask: Ask, now: Instant) {
        if let Err(line) = self.away.gate(ask, now) {
            if let Some(line) = line {
                debug_log_line(line);
            }
            return;
        }
        if ask == Ask::Away {
            if !self.input.text.is_empty() {
                debug_log_line("[awaySummary] skipped: draft input present");
                return;
            }
            if self.rt.running_task_count("local_agent") + self.rt.running_task_count("local_workflow") > 0 {
                debug_log_line("[awaySummary] skipped: background work pending");
                return;
            }
            if crate::tools::extras::wakeup_armed() {
                debug_log_line("[awaySummary] skipped: loop wakeup pending");
                return;
            }
        }
        if let Err(line) = self.away.gate_late(ask) {
            debug_log_line(line);
            return;
        }
        let path = self.rt.session.lock().ok().and_then(|guard| guard.as_ref().map(|session| session.path.clone()));
        let transcript = path.map(|path| Transcript::read(&path)).unwrap_or_default();
        if (ask == Ask::Away && !transcript.eligible()) || transcript.ends_in_recap {
            return;
        }
        if transcript.structured_recap {
            debug_log_line("[awaySummary] skipped: StructuredOutput recap present");
            return;
        }
        let handle = self.spawn_recap(true);
        self.away.start(handle, ask);
    }

    fn spawn_recap(&self, hold: bool) -> tokio::task::JoinHandle<Fork> {
        let scope = self.rt.api.request_scope();
        let rt = self.rt.clone();
        let opts = self.run_options();
        let messages = self.messages[..self.away.fork_len(self.messages.len())].to_vec();
        let noted = if hold { self.away.noted_login() } else { None };
        tokio::spawn(async move {
            if noted.is_some() && crate::oauth::login_since(noted.as_deref()) != crate::oauth::LoginSince::Same {
                return Err(None);
            }
            match scope {
                Ok(scope) => crate::api::send_on_noted_login(noted, crate::agent::side_fork(&rt, &opts, &messages, PROMPT, &scope)).await,
                Err(_) => Err(None),
            }
        })
    }

    fn push_recap(&mut self, text: String) {
        let error = match self.rt.session.lock() {
            Ok(mut guard) => guard
                .as_mut()
                .and_then(|session| session.record_away_summary(&text).err().map(|error| error.to_string())),
            Err(error) => Some(error.to_string()),
        };
        if let Some(error) = error {
            self.push_notice(format!("Could not record session recap: {error}"));
        }
        self.items.push(UiItem::Recap(text));
        self.repin();
    }

    pub(super) fn recap_command(&mut self, args: &str) {
        if !self.away.has_turn() && !recappable(&self.messages) {
            self.finish_recap_command(args, NOTHING.to_string(), false);
            return;
        }
        let handle = self.spawn_recap(false);
        self.away.start_command(args.to_string(), handle);
    }

    pub(super) fn cancel_recap_command(&mut self) {
        if let Some(args) = self.away.cancel_command() {
            self.finish_recap_command(&args, CANCELLED.to_string(), false);
        }
    }

    pub(super) fn finish_recap_command(&mut self, args: &str, text: String, failed: bool) {
        let outcome = failed.then(|| json!({ "kind": "failed" }));
        let mut written = 0;
        let error = match self.rt.session.lock() {
            Ok(mut guard) => match guard.as_mut() {
                Some(session) => session
                    .record_interactive_local_outcome("recap", args, &text, outcome.as_ref(), &mut written)
                    .err()
                    .map(|error| error.to_string()),
                None if self.rt.session_persistence => Some("no session transcript".to_string()),
                None => {
                    written = 2;
                    None
                }
            },
            Err(error) => Some(error.to_string()),
        };
        if written >= 1 {
            self.context_pending.push(ContentBlock::text(format!(
                "<command-name>/recap</command-name>\n            <command-message>recap</command-message>\n            <command-args>{args}</command-args>\n"
            )));
        }
        if written >= 2 {
            self.context_pending.push(ContentBlock::text(format!("<local-command-stdout>{text}</local-command-stdout>\n")));
        }
        if let Some(error) = error {
            self.push_notice(format!("Could not record /recap in the session transcript: {error}"));
            return;
        }
        self.items.push(UiItem::CommandResult(text));
        self.hint_at = Instant::now();
        self.repin();
    }
}

pub(super) fn recap_lines(text: &str, width: u16, theme: &Theme, lines: &mut Vec<Line<'static>>) {
    lines.push(Line::from(""));
    let dim = theme.dim_style();
    let spans = vec![
        Span::styled("recap: ", dim.add_modifier(Modifier::BOLD)),
        Span::styled(text.to_string(), dim.add_modifier(Modifier::ITALIC)),
    ];
    let lead = vec![Span::styled("\u{203b}", dim), Span::raw(" ")];
    lines.extend(wrap_reply_line(spans, lead, width as usize));
}
