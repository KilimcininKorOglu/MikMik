use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use tokio::sync::oneshot;

use super::account::{option_rows, spinner_row};
use super::{head, wrapped, MiscPanel};
use crate::tui::markdown::Theme;
use crate::tui::{memory_panel, App, UiItem};
use crate::web_setup::{self, Checked, Ready, WorkflowScope};

const TITLE: &str = "Connect cloud sessions to GitHub?";
const INTRO: &str = "Cloud sessions require connecting to your GitHub account to clone and push code on your behalf.";
const LOCAL: &str = "Your local credentials are used to authenticate with GitHub";
const NO_WORKFLOW_SCOPE: &str = "Your GitHub CLI token doesn't have the workflow scope. Without it, GitHub rejects pushes that change GitHub Actions workflow files, and pushes to very large repositories can be rejected while GitHub checks for them. You can continue now. To add the scope, run `gh auth refresh -s workflow` and then run /web-setup again: https://cli.github.com/manual/gh_auth_refresh";

enum State {
    Checking(oneshot::Receiver<Option<Checked>>),
    Confirm { ready: Ready, focus: usize },
    Uploading(oneshot::Receiver<Option<String>>),
}

pub(in crate::tui) struct Dialog {
    state: State,
    cancelled: Arc<AtomicBool>,
}

pub(super) fn open(app: &mut App) {
    let cancelled = Arc::new(AtomicBool::new(false));
    let flag = cancelled.clone();
    let (sender, receiver) = oneshot::channel();
    tokio::spawn(async move {
        let _ = sender.send(web_setup::check(&flag).await);
    });
    app.misc_panel = Some(MiscPanel::WebSetup(Dialog { state: State::Checking(receiver), cancelled }));
}

fn finish(app: &mut App, text: Option<String>) {
    app.misc_panel = None;
    match text {
        Some(text) => {
            memory_panel::record_local(app, "web-setup", &text);
            app.items.push(UiItem::DialogResult(text));
        }
        None => memory_panel::record_local(app, "web-setup", "(no content)"),
    }
    app.repin();
}

fn cancel(app: &mut App) {
    if let Some(MiscPanel::WebSetup(dialog)) = &app.misc_panel {
        dialog.cancelled.store(true, Ordering::SeqCst);
    }
    finish(app, None);
}

enum Settled {
    Confirm(Ready),
    Finish(Option<String>),
}

pub(super) fn service(app: &mut App) {
    let Some(MiscPanel::WebSetup(dialog)) = app.misc_panel.as_mut() else { return };
    let settled = match &mut dialog.state {
        State::Checking(receiver) => match receiver.try_recv() {
            Ok(Some(Checked::Confirm(ready))) => Settled::Confirm(ready),
            Ok(Some(Checked::Finish(text))) => Settled::Finish(Some(text)),
            Ok(None) | Err(oneshot::error::TryRecvError::Closed) => Settled::Finish(None),
            Err(oneshot::error::TryRecvError::Empty) => return,
        },
        State::Uploading(receiver) => match receiver.try_recv() {
            Ok(text) => Settled::Finish(text),
            Err(oneshot::error::TryRecvError::Closed) => Settled::Finish(None),
            Err(oneshot::error::TryRecvError::Empty) => return,
        },
        State::Confirm { .. } => return,
    };
    match settled {
        Settled::Confirm(ready) => {
            dialog.state = State::Confirm { ready, focus: 0 };
            app.repin();
        }
        Settled::Finish(text) => finish(app, text),
    }
}

pub(super) fn key(app: &mut App, key: KeyEvent) {
    let Some(MiscPanel::WebSetup(dialog)) = app.misc_panel.as_mut() else { return };
    if key.code == KeyCode::Esc {
        cancel(app);
        return;
    }
    let State::Confirm { focus, .. } = &mut dialog.state else { return };
    let plain = !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);
    let confirmed = match key.code {
        KeyCode::Up | KeyCode::Down | KeyCode::Tab => {
            *focus = 1 - *focus;
            None
        }
        KeyCode::Enter => Some(*focus == 0),
        KeyCode::Char('1') if plain => Some(true),
        KeyCode::Char('2') if plain => Some(false),
        _ => None,
    };
    match confirmed {
        None => app.repin(),
        Some(false) => cancel(app),
        Some(true) => {
            let (sender, receiver) = oneshot::channel();
            let State::Confirm { ready, .. } = std::mem::replace(&mut dialog.state, State::Uploading(receiver)) else {
                return;
            };
            let flag = dialog.cancelled.clone();
            tokio::spawn(async move {
                let _ = sender.send(web_setup::connect(ready.token, &flag).await);
            });
            app.repin();
        }
    }
}

impl Dialog {
    pub fn lines(&self, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let mut out = head(width, TITLE, theme.suggestion);
        out.push(Line::default());
        let message = match &self.state {
            State::Checking(_) => Some("Checking login status\u{2026}"),
            State::Uploading(_) => Some("Connecting GitHub to Claude\u{2026}"),
            State::Confirm { .. } => None,
        };
        if let Some(message) = message {
            let mut row = spinner_row(message, theme);
            row.spans.insert(0, Span::raw("  "));
            out.push(row);
            return out;
        }
        let State::Confirm { ready, focus } = &self.state else { return out };
        let inner = width.saturating_sub(4).max(1);
        let warning = Style::default().fg(theme.warning);
        wrapped(&mut out, "  ", INTRO, inner, Style::default());
        wrapped(&mut out, "  ", LOCAL, inner, theme.dim_style());
        if ready.existing_oauth {
            out.push(Line::default());
            let text = format!(
                "You're already connected via the GitHub App. Continuing replaces your authentication credential for cloud sessions. Your repository access will change to reflect your local token's scopes. You can reconnect the GitHub App from {} later.",
                web_setup::connectors_url()
            );
            wrapped(&mut out, "  ", &text, inner, warning);
        }
        if ready.workflow == WorkflowScope::Missing {
            out.push(Line::default());
            wrapped(&mut out, "  ", NO_WORKFLOW_SCOPE, inner, warning);
        }
        out.push(Line::default());
        let confirm = if ready.existing_oauth { "Replace connection" } else { "Continue" };
        option_rows(&mut out, &[confirm, "Cancel"], *focus, true, theme);
        out
    }
}
