use std::path::PathBuf;
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::text::Line;
use tokio::sync::oneshot;

use super::MiscPanel;
use crate::bridge::teleport::{self as picker, ListAction, ListWindow, StashAction, StashDialog, StashPhase};
use crate::bridge::teleport_stash::{self, Changed};
use crate::cloud::{self, Fetched, ListFailure, SessionSummary};
use crate::tui::markdown::Theme;
use crate::tui::{App, UiItem};

const CANCELLED: &str = "Teleport cancelled";
const RESUMED: &str = "Session resumed";
const STILL_WORKING: &str = "MikMik is still working in this terminal. Wait for it to finish, then pick the session again.";
const EMBEDDED_ROWS: usize = 5;

type Listed = Result<Vec<SessionSummary>, ListFailure>;

enum Phase {
    Stash { dialog: StashDialog, work: StashWork },
    Loading { retrying: bool, listed: oneshot::Receiver<Listed> },
    Failed(ListFailure),
    Ready,
    Resuming { index: usize, fetched: oneshot::Receiver<Result<Fetched, String>> },
    Pulling { index: usize, fetched: Option<Fetched> },
}

enum StashWork {
    Listing(oneshot::Receiver<Result<Changed, String>>),
    Stashing(oneshot::Receiver<Result<bool, String>>),
    Checking(oneshot::Receiver<bool>),
    Idle,
}

fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> oneshot::Receiver<T> {
    let (sender, receiver) = oneshot::channel();
    tokio::task::spawn_blocking(move || {
        let _ = sender.send(work());
    });
    receiver
}

pub(in crate::tui) struct Teleport {
    phase: Phase,
    sessions: Vec<SessionSummary>,
    window: ListWindow,
    repo: Option<String>,
    cwd: PathBuf,
    start: Instant,
    intro: Option<String>,
    notice: Option<String>,
}

enum Outcome {
    Stay,
    Close(String),
}

fn list(repo: Option<String>) -> oneshot::Receiver<Listed> {
    let (sender, receiver) = oneshot::channel();
    tokio::spawn(async move {
        let listed = cloud::list_sessions().await.map(|sessions| match &repo {
            Some(repo) => sessions.into_iter().filter(|session| session.repo.as_deref() == Some(repo.as_str())).collect(),
            None => sessions,
        });
        let _ = sender.send(listed);
    });
    receiver
}

impl Teleport {
    pub(in crate::tui) fn new(cwd: PathBuf) -> Teleport {
        let repo = cloud::current_repo(&cwd);
        let phase = if teleport_stash::checkout_clean(&cwd) {
            Phase::Loading { retrying: false, listed: list(repo.clone()) }
        } else {
            let root = cwd.clone();
            Phase::Stash { dialog: StashDialog::new(false), work: StashWork::Listing(blocking(move || teleport_stash::changed_files(&root))) }
        };
        Teleport { phase, sessions: Vec::new(), window: ListWindow::new(0), repo, cwd, start: Instant::now(), intro: None, notice: None }
    }

    fn resume(&mut self, index: usize) {
        let (sender, receiver) = oneshot::channel();
        let id = self.sessions[index].id.clone();
        let cwd = self.cwd.clone();
        tokio::spawn(async move {
            let _ = sender.send(cloud::fetch_for_teleport(&id, &cwd, |_| {}).await);
        });
        self.notice = None;
        self.phase = Phase::Resuming { index, fetched: receiver };
    }

    fn key(&mut self, key: KeyEvent) -> Outcome {
        let cancel = key.code == KeyCode::Esc || picker::ctrl(&key, 'c');
        if let Phase::Stash { dialog, work } = &mut self.phase {
            match dialog.key(&key) {
                StashAction::Cancel => return Outcome::Close(CANCELLED.into()),
                StashAction::Stash => {
                    dialog.phase = StashPhase::Stashing;
                    let root = self.cwd.clone();
                    *work = StashWork::Stashing(blocking(move || teleport_stash::stash(&root, teleport_stash::STASH_MESSAGE)));
                }
                StashAction::None => {}
            }
            return Outcome::Stay;
        }
        match self.phase {
            Phase::Loading { .. } if cancel => Outcome::Close(CANCELLED.into()),
            Phase::Failed(_) if cancel || key.code == KeyCode::Enter => Outcome::Close(CANCELLED.into()),
            Phase::Failed(_) if picker::ctrl(&key, 'r') => {
                self.phase = Phase::Loading { retrying: true, listed: list(self.repo.clone()) };
                Outcome::Stay
            }
            Phase::Ready => match picker::list_key(&key, &mut self.window) {
                ListAction::Cancel => Outcome::Close(CANCELLED.into()),
                ListAction::Choose(index) => {
                    self.resume(index);
                    Outcome::Stay
                }
                ListAction::None => Outcome::Stay,
            },
            _ => Outcome::Stay,
        }
    }

    fn poll(&mut self) -> Outcome {
        if let Phase::Stash { dialog, work } = &mut self.phase {
            match work {
                StashWork::Listing(listed) => match listed.try_recv() {
                    Ok(listed) => {
                        dialog.listed(listed);
                        *work = StashWork::Idle;
                    }
                    Err(oneshot::error::TryRecvError::Empty) => {}
                    Err(oneshot::error::TryRecvError::Closed) => {
                        dialog.listed(Err("the listing stopped".into()));
                        *work = StashWork::Idle;
                    }
                },
                StashWork::Stashing(stashed) => match stashed.try_recv() {
                    Ok(stashed) => {
                        *work = if dialog.stashed(stashed) {
                            let root = self.cwd.clone();
                            StashWork::Checking(blocking(move || teleport_stash::checkout_clean(&root)))
                        } else {
                            StashWork::Idle
                        };
                    }
                    Err(oneshot::error::TryRecvError::Empty) => {}
                    Err(oneshot::error::TryRecvError::Closed) => {
                        dialog.stashed(Ok(false));
                        *work = StashWork::Idle;
                    }
                },
                StashWork::Checking(clean) => match clean.try_recv() {
                    Ok(true) => self.phase = Phase::Loading { retrying: false, listed: list(self.repo.clone()) },
                    Ok(false) | Err(oneshot::error::TryRecvError::Closed) => *work = StashWork::Idle,
                    Err(oneshot::error::TryRecvError::Empty) => {}
                },
                StashWork::Idle => {}
            }
            return Outcome::Stay;
        }
        match &mut self.phase {
            Phase::Loading { listed, .. } => match listed.try_recv() {
                Ok(Ok(sessions)) => {
                    self.window = ListWindow::new(sessions.len());
                    self.sessions = sessions;
                    self.phase = Phase::Ready;
                }
                Ok(Err(failure)) => self.phase = Phase::Failed(failure),
                Err(oneshot::error::TryRecvError::Empty) => {}
                Err(oneshot::error::TryRecvError::Closed) => self.phase = Phase::Failed(ListFailure::Failed("the listing stopped".into())),
            },
            Phase::Resuming { index, fetched } => match fetched.try_recv() {
                Ok(Ok(fetched)) => self.phase = Phase::Pulling { index: *index, fetched: Some(fetched) },
                Ok(Err(message)) => return Outcome::Close(message),
                Err(oneshot::error::TryRecvError::Empty) => {}
                Err(oneshot::error::TryRecvError::Closed) => return Outcome::Close("Failed to fetch session from Sessions API".into()),
            },
            Phase::Stash { .. } | Phase::Failed(_) | Phase::Ready | Phase::Pulling { .. } => {}
        }
        if matches!(self.phase, Phase::Ready) {
            let rows = crossterm::terminal::size().map(|(_, rows)| rows as usize).unwrap_or(24);
            self.window.resize(self.sessions.len().min(EMBEDDED_ROWS).min(rows.saturating_sub(13)).max(1));
        }
        Outcome::Stay
    }

    pub(in crate::tui) fn lines(&self, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        match &self.phase {
            Phase::Stash { dialog, .. } => dialog.lines(width, theme),
            Phase::Loading { retrying, .. } => picker::loading_lines(self.start, *retrying, theme),
            Phase::Failed(failure) => picker::failure_lines(failure, width, theme),
            Phase::Ready if self.sessions.is_empty() => picker::empty_lines(self.repo.as_deref(), theme),
            Phase::Ready => {
                let mut lines = picker::list_lines(&self.sessions, &self.window, self.repo.as_deref(), self.intro.as_deref(), width, theme);
                if let Some(detail) = &self.notice {
                    let error = ratatui::style::Style::default().fg(theme.error);
                    let notice = [
                        Line::from(vec![ratatui::text::Span::raw(" "), ratatui::text::Span::styled("✗ Couldn't resume the session", error)]),
                        Line::from(vec![ratatui::text::Span::raw("   "), ratatui::text::Span::styled(detail.clone(), theme.dim_style())]),
                    ];
                    lines.splice(1..1, notice);
                }
                lines
            }
            Phase::Resuming { index, .. } | Phase::Pulling { index, .. } => picker::resuming_lines(self.start, &self.sessions[*index].title, theme),
        }
    }
}

fn has_conversation(app: &App) -> bool {
    app.messages.iter().any(|message| message.role == "assistant") || app.items.iter().any(|item| matches!(item, UiItem::CompactSummary(_)))
}

fn persisted(app: &App) -> bool {
    app.rt.session_persistence && app.rt.session.lock().is_ok_and(|session| session.as_ref().is_some_and(|session| session.path.is_file()))
}

fn intro_line(app: &App) -> String {
    let conversation = has_conversation(app);
    let resumable = conversation && persisted(app);
    let kept = resumable && crate::flags::on("tengu_mellow_prism");
    let mut line = String::from("The cloud session you pick comes to this computer");
    line.push_str(if conversation && !kept { " and replaces the session you're in, which /resume won't bring back." } else { "." });
    if kept {
        line.push_str(" The session you're in is kept, and /resume brings it back.");
    }
    if resumable && !kept {
        line.push_str(" To keep this session resumable, cancel, run /clear, then run /teleport again.");
    }
    line
}

fn last_turn_uuid(app: &App) -> Option<String> {
    let path = app.rt.session.lock().ok()?.as_ref()?.path.clone();
    crate::session::read_rows(&path)
        .iter()
        .rev()
        .find(|row| {
            let kind = row.get("type").and_then(serde_json::Value::as_str);
            kind == Some("assistant") || kind == Some("system") && row.get("subtype").and_then(serde_json::Value::as_str) == Some("compact_boundary")
        })
        .and_then(|row| row.get("uuid").and_then(serde_json::Value::as_str).map(str::to_string))
}

async fn pull_into_new_session(app: &mut App, fetched: &Fetched) -> Result<(), String> {
    if !has_conversation(app) || !persisted(app) {
        return Ok(());
    }
    if last_turn_uuid(app).is_some_and(|uuid| fetched.holds(&uuid)) || !crate::flags::on("tengu_mellow_prism") {
        return Ok(());
    }
    if app.agent.is_some() {
        return Err(STILL_WORKING.to_string());
    }
    let carried = app.session_titles.custom.clone();
    app.clear_now_titled(carried).await.map(drop)
}

impl App {
    pub(in crate::tui) async fn service_teleport_pull(&mut self) {
        let Some(MiscPanel::Teleport(dialog)) = self.misc_panel.as_mut() else { return };
        let Phase::Pulling { fetched, .. } = &mut dialog.phase else { return };
        let Some(fetched) = fetched.take() else { return };
        let echo = command_echo(self);
        match pull_into_new_session(self, &fetched).await {
            Ok(()) => resumed(self, fetched, echo),
            Err(message) => {
                if let Some(MiscPanel::Teleport(dialog)) = self.misc_panel.as_mut() {
                    dialog.phase = Phase::Ready;
                    dialog.notice = Some(message);
                }
                self.repin();
            }
        }
    }
}

pub(super) fn key(app: &mut App, key: KeyEvent) {
    let Some(MiscPanel::Teleport(dialog)) = app.misc_panel.as_mut() else { return };
    let outcome = dialog.key(key);
    finish(app, outcome);
}

pub(super) fn service(app: &mut App) {
    if matches!(&app.misc_panel, Some(MiscPanel::Teleport(dialog)) if dialog.intro.is_none()) {
        let intro = intro_line(app);
        if let Some(MiscPanel::Teleport(dialog)) = app.misc_panel.as_mut() {
            if let Phase::Stash { dialog: stash, .. } = &mut dialog.phase {
                stash.intro = Some(intro.clone());
            }
            dialog.intro = Some(intro);
        }
    }
    let Some(MiscPanel::Teleport(dialog)) = app.misc_panel.as_mut() else { return };
    let outcome = dialog.poll();
    finish(app, outcome);
}

fn finish(app: &mut App, outcome: Outcome) {
    match outcome {
        Outcome::Stay => {}
        Outcome::Close(text) => close(app, text),
    }
}

fn close(app: &mut App, text: String) {
    app.misc_panel = None;
    app.items.push(UiItem::CommandResult(text));
    app.repin();
}

fn command_echo(app: &App) -> Option<crate::tui::Prompt> {
    match app.items.last() {
        Some(UiItem::User(text)) if text.starts_with('/') => Some(text.clone()),
        _ => None,
    }
}

fn resumed(app: &mut App, fetched: Fetched, echo: Option<crate::tui::Prompt>) {
    let text = match cloud::pulled_conversation(fetched) {
        Ok((messages, records, warning)) => {
            let rc_notice = app.rc_before_switch(None);
            take_over(app, messages, &records, warning, echo);
            if let Some(notice) = rc_notice {
                app.push_notice(notice);
            }
            RESUMED.to_string()
        }
        Err(message) => message,
    };
    close(app, text);
}

fn take_over(app: &mut App, messages: Vec<crate::api::Message>, records: &[serde_json::Value], warning: Option<&str>, echo: Option<crate::tui::Prompt>) {
    app.messages = messages;
    app.context_pending = crate::tui::context_history::take_pending(&mut app.messages);
    app.last_context_tokens = None;
    app.last_context_message_count = 0;
    app.items = crate::tui::restored_records(records, &app.messages, &app.model, &app.clock, app.show_message_timestamps).into();
    app.active_assistant = None;
    app.source_turn_session = None;
    app.completed_source_reply = None;
    app.items.extend(warning.map(|warning| UiItem::CloudNotice(warning.to_string())));
    app.items.extend(echo.map(UiItem::User));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::Message;

    fn screen(lines: Vec<Line<'static>>, width: u16) -> Vec<String> {
        use ratatui::widgets::{Paragraph, Widget};
        let area = ratatui::layout::Rect::new(0, 0, width, lines.len() as u16);
        let mut buffer = ratatui::buffer::Buffer::empty(area);
        Paragraph::new(lines).render(area, &mut buffer);
        (0..area.height)
            .map(|y| (0..area.width).map(|x| buffer[(x, y)].symbol()).collect::<String>().trim_end().to_string())
            .collect()
    }

    const KEPT: &str = "The cloud session you pick comes to this computer. The session you're in is kept, and /resume brings it back.";

    fn summary() -> SessionSummary {
        SessionSummary { id: "s1".into(), title: "Fix the build".into(), repo: None, updated_at: None, bridge: false }
    }

    #[test]
    fn the_intro_line_opens_the_stash_question_and_the_session_list() {
        let theme = Theme::for_name("dark");
        let switches = " Teleport switches git branches, and these files have changes:".to_string();
        let mut stash = StashDialog::new(false);
        stash.intro = Some(KEPT.into());
        stash.listed(Ok(Changed { tracked: vec!["src/main.rs".into()], untracked: Vec::new() }));
        let rows = screen(stash.lines(120, &theme), 120);
        assert_eq!(rows[3..6], [format!(" {KEPT}"), String::new(), switches.clone()]);
        stash.phase = StashPhase::Stashing;
        assert_eq!(screen(stash.lines(120, &theme), 120)[3], switches);
        let mut launch = StashDialog::new(true);
        launch.intro = Some(KEPT.into());
        launch.listed(Ok(Changed { tracked: vec!["src/main.rs".into()], untracked: Vec::new() }));
        assert_eq!(screen(launch.lines(120, &theme), 120)[3], switches);

        let rows = screen(picker::list_lines(&[summary()], &ListWindow::new(1), None, Some(KEPT), 120, &theme), 120);
        assert_eq!(rows[3..5], [format!(" {KEPT}"), String::new()]);
        assert!(rows[5].ends_with("Session Title"), "{rows:?}");
    }

    #[tokio::test]
    async fn a_pull_moves_the_conversation_here_to_a_new_session_that_resume_brings_back() {
        let cwd = crate::platform::canonicalize(std::env::temp_dir()).unwrap().join(format!("teleport-pull-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let (mut app, _events) = App::for_test(&cwd);
        let mut rt = crate::tools::Runtime::for_test(&cwd);
        rt.session_persistence = true;
        app.rt = std::sync::Arc::new(rt);
        assert_eq!(intro_line(&app), "The cloud session you pick comes to this computer.");

        let mut session = crate::session::Session::create(&cwd, &app.model, None, None).unwrap();
        session.append_message(&Message::user("fix the build"), crate::session::InteractiveMessageOrigin::Typed { permission_mode: "default" }).unwrap();
        let answer = uuid::Uuid::new_v4().to_string();
        session.write_record(serde_json::json!({"type": "assistant", "uuid": answer, "sessionId": session.id, "message": {"role": "assistant", "content": [{"type": "text", "text": "Fixed."}]}}));
        let (old_id, old_path) = (session.id.clone(), session.path.clone());
        *app.rt.session.lock().unwrap() = Some(session);
        app.rt.api.replace_session_id(&old_id).unwrap();
        app.session_id = old_id.clone();
        app.session_titles.custom = Some("build fix".into());
        let mut reply = Message::user("Fixed.");
        reply.role = "assistant".into();
        app.messages = vec![Message::user("fix the build"), reply];
        assert_eq!(intro_line(&app), KEPT);

        let records = vec![
            serde_json::json!({"type": "user", "uuid": "c1", "parentUuid": null, "message": {"role": "user", "content": "hello from the cloud"}}),
            serde_json::json!({"type": "assistant", "uuid": "c2", "parentUuid": "c1", "message": {"role": "assistant", "content": [{"type": "text", "text": "Hi."}]}}),
        ];
        let pulling = |records: Vec<serde_json::Value>| Teleport {
            phase: Phase::Pulling { index: 0, fetched: Some(Fetched::of_records(records)) },
            sessions: vec![summary()],
            window: ListWindow::new(1),
            repo: None,
            cwd: cwd.clone(),
            start: Instant::now(),
            intro: Some(KEPT.into()),
            notice: None,
        };

        app.agent = Some(tokio::spawn(std::future::pending()));
        app.misc_panel = Some(MiscPanel::Teleport(pulling(records.clone())));
        app.service_teleport_pull().await;
        let Some(MiscPanel::Teleport(dialog)) = &app.misc_panel else { panic!("the picker stays open") };
        assert!(matches!(dialog.phase, Phase::Ready));
        assert_eq!(dialog.notice.as_deref(), Some(STILL_WORKING));
        assert_eq!(app.session_id, old_id);
        app.agent.take().unwrap().abort();

        app.misc_panel = Some(MiscPanel::Teleport(pulling(records)));
        app.service_teleport_pull().await;
        assert!(app.misc_panel.is_none());
        assert!(matches!(app.items.last(), Some(UiItem::CommandResult(text)) if text == RESUMED));
        assert_ne!(app.session_id, old_id, "the pulled session comes into a new one");
        assert_eq!(app.session_titles.custom.as_deref(), Some("build fix"), "the new session carries the name");
        assert!(app.messages.iter().any(|message| message.role == "assistant"));
        assert!(crate::session::read_rows(&old_path).iter().any(|row| row["uuid"] == answer.as_str()));
        assert!(crate::session::list_sessions(&cwd).iter().any(|listed| listed.id == old_id));
        std::mem::forget(app);
        let _ = std::fs::remove_dir_all(&cwd);
    }
}
