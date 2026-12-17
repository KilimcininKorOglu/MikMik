use std::sync::atomic::{AtomicUsize, Ordering};
use std::future::Future;
use std::path::Path;
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::backend::CrosstermBackend;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::{Terminal, TerminalOptions, Viewport};

use crate::ansi::AnsiStdout;
use super::teleport_stash;
use crate::cloud::{self, ListFailure, SessionSummary, TeleportStep, Teleported};
use crate::tui::markdown::Theme;

const TICK: Duration = Duration::from_millis(20);

struct InlineScreen {
    terminal: Option<Terminal<CrosstermBackend<AnsiStdout>>>,
    height: u16,
}

impl InlineScreen {
    fn new() -> InlineScreen {
        InlineScreen { terminal: None, height: 0 }
    }

    fn draw(&mut self, lines: Vec<Line<'static>>) {
        let rows = crossterm::terminal::size().map(|(_, rows)| rows).unwrap_or(24);
        let wanted = (lines.len() as u16).clamp(1, rows.max(1));
        if self.terminal.is_none() || wanted > self.height {
            if let Some(terminal) = self.terminal.as_mut() {
                let top = terminal.get_frame().area().y;
                let _ = terminal.clear();
                let _ = terminal.set_cursor_position((0, top));
            }
            let options = TerminalOptions { viewport: Viewport::Inline(wanted) };
            self.terminal = Terminal::with_options(CrosstermBackend::new(AnsiStdout::new()), options).ok();
            self.height = wanted;
        }
        if let Some(terminal) = self.terminal.as_mut() {
            let _ = terminal.hide_cursor();
            let _ = terminal.draw(|frame| frame.render_widget(Paragraph::new(lines), frame.area()));
        }
    }

    fn erase(&mut self) {
        if let Some(mut terminal) = self.terminal.take() {
            let top = terminal.get_frame().area().y;
            let _ = terminal.clear();
            let _ = terminal.set_cursor_position((0, top));
            let _ = terminal.show_cursor();
        }
        self.height = 0;
    }
}

fn bold() -> Style {
    Style::default().add_modifier(Modifier::BOLD)
}

fn spinner_glyph(start: Instant) -> &'static str {
    const FRAMES: [&str; 6] = ["·", "✢", "✳", "✶", "✻", "✽"];
    const GHOSTTY: [&str; 6] = ["·", "✢", "✳", "✶", "✻", "✻"];
    let frames = if crate::runtime_env::var("TERM").as_deref() == Ok("xterm-ghostty") { GHOSTTY } else { FRAMES };
    let step = (start.elapsed().as_millis() / 120) as usize % 12;
    frames[if step < 6 { step } else { 11 - step }]
}

fn width(text: &str) -> usize {
    bun_width::width(text)
}

fn truncate(text: &str, max: usize) -> String {
    if width(text) <= max {
        return text.to_string();
    }
    if max <= 1 {
        return "…".to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for grapheme in bun_width::graphemes::graphemes(text) {
        let w = bun_width::width(grapheme);
        if used + w > max - 1 {
            break;
        }
        out.push_str(grapheme);
        used += w;
    }
    out.push('…');
    out
}

fn pad(text: &str, to: usize) -> String {
    format!("{text}{}", " ".repeat(to.saturating_sub(width(text))))
}

fn wrap(text: &str, max: usize) -> Vec<String> {
    let max = max.max(1);
    let mut rows = Vec::new();
    for paragraph in text.trim_end_matches('\n').split('\n') {
        let mut row = String::new();
        for word in paragraph.split(' ') {
            let candidate = if row.is_empty() { word.to_string() } else { format!("{row} {word}") };
            if width(&candidate) <= max || row.is_empty() {
                row = candidate;
            } else {
                rows.push(std::mem::take(&mut row));
                row = word.to_string();
            }
            while width(&row) > max {
                let head: String = truncate_exact(&row, max);
                row = row[head.len()..].to_string();
                rows.push(head);
            }
        }
        rows.push(row);
    }
    rows
}

fn truncate_exact(text: &str, max: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for grapheme in bun_width::graphemes::graphemes(text) {
        let w = bun_width::width(grapheme);
        if used + w > max {
            break;
        }
        out.push_str(grapheme);
        used += w;
    }
    out
}

fn relative_time(at: Option<chrono::DateTime<chrono::Utc>>, now: chrono::DateTime<chrono::Utc>) -> String {
    const UNITS: [(i64, &str); 7] =
        [(31_536_000, "y"), (2_592_000, "mo"), (604_800, "w"), (86_400, "d"), (3_600, "h"), (60, "m"), (1, "s")];
    let Some(at) = at else {
        return "in 0s".to_string();
    };
    let seconds = (at - now).num_milliseconds() / 1000;
    for (size, unit) in UNITS {
        if seconds.abs() >= size {
            let count = seconds / size;
            return if seconds < 0 { format!("{}{unit} ago", count.abs()) } else { format!("in {count}{unit}") };
        }
    }
    if seconds <= 0 { "0s ago".to_string() } else { "in 0s".to_string() }
}

fn pending_keys() -> Vec<KeyEvent> {
    let mut keys = Vec::new();
    while event::poll(Duration::ZERO).unwrap_or(false) {
        if let Ok(Event::Key(key)) = event::read() {
            if key.kind != KeyEventKind::Release {
                keys.push(key);
            }
        }
    }
    keys
}

pub(crate) fn ctrl(key: &KeyEvent, c: char) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char(c)
}

pub(crate) struct ListWindow {
    len: usize,
    pub(crate) focus: usize,
    from: usize,
    count: usize,
}

impl ListWindow {
    pub(crate) fn new(len: usize) -> ListWindow {
        ListWindow { len, focus: 0, from: 0, count: 1 }
    }

    fn to(&self) -> usize {
        (self.from + self.count).min(self.len)
    }

    pub(crate) fn resize(&mut self, count: usize) {
        self.count = count.max(1).min(self.len.max(1));
        if self.focus >= self.to() {
            self.from = (self.focus + 1).saturating_sub(self.count);
        }
        self.from = self.from.min(self.len.saturating_sub(self.count));
    }

    fn next(&mut self) {
        if self.focus + 1 >= self.len {
            self.focus = 0;
            self.from = 0;
            return;
        }
        self.focus += 1;
        if self.focus >= self.to() {
            let end = self.len.min(self.to() + 1);
            self.from = end.saturating_sub(self.count);
        }
    }

    fn previous(&mut self) {
        if self.focus == 0 {
            self.focus = self.len.saturating_sub(1);
            self.from = self.len.saturating_sub(self.count);
            return;
        }
        self.focus -= 1;
        if self.focus <= self.from {
            self.from = self.from.saturating_sub(1);
        }
    }

    fn next_page(&mut self) {
        self.focus = (self.focus + self.count).min(self.len.saturating_sub(1));
        let end = self.len.min(self.focus + 1);
        self.from = end.saturating_sub(self.count);
    }

    fn previous_page(&mut self) {
        self.focus = self.focus.saturating_sub(self.count);
        self.from = self.focus;
    }

    fn set_focus(&mut self, index: usize) {
        if index >= self.from && index < self.to() {
            self.focus = index;
            return;
        }
        if index < self.from {
            self.from = index;
        } else {
            self.from = (index + 1).saturating_sub(self.count);
        }
        self.focus = index;
    }
}

const UPDATED: &str = "Updated";
const ORIGIN: &str = "Origin";
const REMOTE_CONTROL: &str = "Remote Control";
const GAP: &str = "  ";

pub(crate) fn list_lines(
    sessions: &[SessionSummary],
    window: &ListWindow,
    repo: Option<&str>,
    intro: Option<&str>,
    columns: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let dim = theme.dim_style();
    let accent = Style::default().fg(theme.suggestion);
    let now = chrono::Utc::now();
    let times: Vec<String> = sessions.iter().map(|session| relative_time(session.updated_at, now)).collect();
    let time_width = times.iter().map(|time| width(time)).max().unwrap_or(0).max(UPDATED.len());
    let bridge = sessions.iter().any(|session| session.bridge);
    let origin_width = ORIGIN.len().max(REMOTE_CONTROL.len());
    let origin_column = if bridge { origin_width + GAP.len() } else { 0 };
    let digits = sessions.len().to_string().len();
    let index_column = digits + 2;
    let title_width = columns.saturating_sub(4 + index_column + time_width + GAP.len() + origin_column);

    let mut heading = vec![Span::raw(" "), Span::styled("Select a session to resume", bold())];
    if sessions.len() > window.count {
        heading.push(Span::styled(format!(" ({} of {})", window.focus + 1, sessions.len()), dim));
    }
    if let Some(repo) = repo {
        heading.push(Span::styled(format!(" ({repo})"), dim));
    }
    heading.push(Span::styled(":", bold()));

    let mut header = format!("{}{GAP}", pad(UPDATED, time_width));
    if bridge {
        header.push_str(&format!("{}{GAP}", pad(ORIGIN, origin_width)));
    }
    header.push_str("Session Title");

    let mut lines = vec![Line::default(), Line::from(heading), Line::default()];
    if let Some(intro) = intro {
        for row in wrap(intro, columns.saturating_sub(2).max(1)) {
            lines.push(Line::from(vec![Span::raw(" "), Span::raw(row)]));
        }
        lines.push(Line::default());
    }
    lines.push(Line::from(vec![Span::raw(" ".repeat(1 + 2 + index_column)), Span::styled(header, bold())]));
    for index in window.from..window.to() {
        let session = &sessions[index];
        let focused = index == window.focus;
        let marker = if focused {
            Span::styled("❯", accent)
        } else if index == window.from && window.from > 0 {
            Span::styled("↑", dim)
        } else if index + 1 == window.to() && window.to() < window.len {
            Span::styled("↓", dim)
        } else {
            Span::raw(" ")
        };
        let label = if focused { accent } else { Style::default() };
        let mut row = vec![
            Span::raw(" "),
            marker,
            Span::raw(" "),
            Span::styled(pad(&format!("{}.", index + 1), digits + 2), dim),
            Span::styled(format!("{}{GAP}", pad(&times[index], time_width)), label),
        ];
        if bridge {
            row.push(Span::styled(pad(if session.bridge { REMOTE_CONTROL } else { "" }, origin_width), dim));
            row.push(Span::styled(GAP, label));
        }
        row.push(Span::styled(truncate(&session.title, title_width), label));
        lines.push(Line::from(row));
    }
    lines.push(Line::default());
    lines.push(Line::from(vec![
        Span::raw(" "),
        Span::styled("↑/↓ to select · Enter to confirm · Esc to cancel", dim),
    ]));
    lines.push(Line::default());
    lines
}

fn spinner_row(start: Instant, message: &str, theme: &Theme) -> Line<'static> {
    Line::from(vec![
        Span::raw(" "),
        Span::styled(spinner_glyph(start), Style::default().fg(theme.text)),
        Span::raw(" "),
        Span::styled(message.to_string(), bold()),
    ])
}

pub(crate) fn loading_lines(start: Instant, retrying: bool, theme: &Theme) -> Vec<Line<'static>> {
    let subtitle = if retrying { "Retrying…" } else { "Fetching your Claude Code sessions…" };
    vec![
        Line::default(),
        spinner_row(start, " Loading Claude Code sessions…", theme),
        Line::from(vec![Span::raw(" "), Span::styled(subtitle, theme.dim_style())]),
        Line::default(),
    ]
}

pub(crate) fn empty_lines(repo: Option<&str>, theme: &Theme) -> Vec<Line<'static>> {
    let dim = theme.dim_style();
    let mut found = "No Claude Code sessions found".to_string();
    if let Some(repo) = repo {
        found.push_str(&format!(" for {repo}"));
    }
    vec![
        Line::default(),
        Line::from(vec![Span::raw(" "), Span::styled(found, bold())]),
        Line::default(),
        Line::from(vec![
            Span::raw(" "),
            Span::styled("Press ", dim),
            Span::styled("Esc", dim.add_modifier(Modifier::BOLD)),
            Span::styled(" to cancel", dim),
        ]),
        Line::default(),
    ]
}

enum FailureKind {
    Refused(String),
    Network,
    Auth,
    Api,
    Other,
}

fn failure_kind(failure: &ListFailure) -> FailureKind {
    let message = match failure {
        ListFailure::Refused(message) => return FailureKind::Refused(message.clone()),
        ListFailure::Failed(message) => message.to_lowercase(),
    };
    let has = |needle: &str| message.contains(needle);
    if has("fetch") || has("network") || has("timeout") {
        FailureKind::Network
    } else if ["auth", "token", "permission", "oauth", "not authenticated", "/login", "console account", "403"]
        .iter()
        .any(|needle| has(needle))
    {
        FailureKind::Auth
    } else if has("api") || has("rate limit") || has("500") || has("529") {
        FailureKind::Api
    } else {
        FailureKind::Other
    }
}

pub(crate) fn failure_lines(failure: &ListFailure, columns: usize, theme: &Theme) -> Vec<Line<'static>> {
    let dim = theme.dim_style();
    let dim_bold = dim.add_modifier(Modifier::BOLD);
    let text_width = columns.saturating_sub(2);
    let mut lines = vec![
        Line::default(),
        Line::from(vec![
            Span::raw(" "),
            Span::styled("Error loading Claude Code sessions", bold().fg(theme.error)),
        ]),
        Line::default(),
    ];
    let mut push_dim = |text: &str| {
        for row in wrap(text, text_width) {
            lines.push(Line::from(vec![Span::raw(" "), Span::styled(row, dim)]));
        }
    };
    match failure_kind(failure) {
        FailureKind::Refused(message) => push_dim(&message),
        FailureKind::Network => push_dim("Check your internet connection"),
        FailureKind::Auth => {
            push_dim("Teleport requires a Claude account");
            lines.push(Line::from(vec![
                Span::raw(" "),
                Span::styled("Run ", dim),
                Span::styled("/login", dim_bold),
                Span::styled(" and select \"Claude account with subscription\"", dim),
            ]));
        }
        FailureKind::Api => push_dim("Sorry, Claude encountered an error"),
        FailureKind::Other => push_dim("Sorry, Claude Code encountered an error"),
    }
    lines.push(Line::default());
    lines.push(Line::from(vec![
        Span::raw(" "),
        Span::styled("Press ", dim),
        Span::styled("Ctrl+R", dim_bold),
        Span::styled(" to retry · Press ", dim),
        Span::styled("Esc", dim_bold),
        Span::styled(" to cancel", dim),
    ]));
    lines.push(Line::default());
    lines
}

pub(crate) fn resuming_lines(start: Instant, title: &str, theme: &Theme) -> Vec<Line<'static>> {
    vec![
        Line::default(),
        spinner_row(start, "Resuming session…", theme),
        Line::from(vec![Span::raw(" "), Span::styled(format!("Loading \"{title}\"…"), theme.dim_style())]),
        Line::default(),
    ]
}

fn resume_failed_lines(message: &str, columns: usize, theme: &Theme) -> Vec<Line<'static>> {
    let dim = theme.dim_style();
    let mut lines = vec![
        Line::default(),
        Line::from(vec![Span::raw(" "), Span::styled("Failed to resume session", bold().fg(theme.error))]),
    ];
    for row in wrap(message, columns.saturating_sub(2)) {
        lines.push(Line::from(vec![Span::raw(" "), Span::styled(row, dim)]));
    }
    lines.push(Line::default());
    lines.push(Line::from(vec![Span::raw(" "), Span::styled("Esc to cancel", dim.add_modifier(Modifier::ITALIC))]));
    lines.push(Line::default());
    lines
}

enum Phase {
    Loading { retrying: bool },
    Failed(ListFailure),
    Ready,
    Resuming(usize),
    ResumeFailed(String),
}

pub(crate) enum ListAction {
    Cancel,
    Choose(usize),
    None,
}

pub(crate) fn list_key(key: &KeyEvent, window: &mut ListWindow) -> ListAction {
    if window.len == 0 {
        return match key.code {
            KeyCode::Esc => ListAction::Cancel,
            _ if ctrl(key, 'c') => ListAction::Cancel,
            _ => ListAction::None,
        };
    }
    match key.code {
        KeyCode::Esc => return ListAction::Cancel,
        _ if ctrl(key, 'c') => return ListAction::Cancel,
        _ if ctrl(key, 'n') => window.next(),
        _ if ctrl(key, 'p') => window.previous(),
        KeyCode::Down | KeyCode::Char('j') => window.next(),
        KeyCode::Up | KeyCode::Char('k') => window.previous(),
        KeyCode::PageDown => window.next_page(),
        KeyCode::PageUp => window.previous_page(),
        KeyCode::Home => window.set_focus(0),
        KeyCode::End => window.set_focus(window.len - 1),
        KeyCode::Enter => return ListAction::Choose(window.focus),
        KeyCode::Char(digit @ '1'..='9') if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT => {
            let index = digit as usize - '1' as usize;
            if index < window.len {
                return ListAction::Choose(index);
            }
        }
        _ => {}
    }
    ListAction::None
}

pub async fn pick(cwd: &Path, theme: &Theme) -> Result<Option<Teleported>, String> {
    let _ = crossterm::terminal::enable_raw_mode();
    let outcome = if ask_to_stash(cwd, theme).await { run_picker(cwd, theme).await } else { None };
    let _ = crossterm::terminal::disable_raw_mode();
    Ok(outcome)
}

enum Wake {
    Listed(Result<Vec<SessionSummary>, ListFailure>),
    Fetched(Result<cloud::Fetched, String>),
    Tick,
}

async fn run_picker(cwd: &Path, theme: &Theme) -> Option<Teleported> {
    let repo = cloud::current_repo(cwd);
    let mut screen = InlineScreen::new();
    let start = Instant::now();
    let mut phase = Phase::Loading { retrying: false };
    let mut sessions: Vec<SessionSummary> = Vec::new();
    let mut window = ListWindow::new(0);
    let mut loading = Some(Box::pin(cloud::list_sessions()));
    let mut resuming: Option<std::pin::Pin<Box<dyn Future<Output = Result<cloud::Fetched, String>> + Send + '_>>> = None;
    loop {
        let (columns, rows) = crossterm::terminal::size().map(|(c, r)| (c as usize, r as usize)).unwrap_or((80, 24));
        let lines = match &phase {
            Phase::Loading { retrying } => loading_lines(start, *retrying, theme),
            Phase::Failed(failure) => failure_lines(failure, columns, theme),
            Phase::Ready if sessions.is_empty() => empty_lines(repo.as_deref(), theme),
            Phase::Ready => {
                window.resize(sessions.len().min(rows.saturating_sub(8)).max(1));
                list_lines(&sessions, &window, repo.as_deref(), None, columns, theme)
            }
            Phase::Resuming(index) => resuming_lines(start, &sessions[*index].title, theme),
            Phase::ResumeFailed(message) => resume_failed_lines(message, columns, theme),
        };
        screen.draw(lines);

        for key in pending_keys() {
            match &phase {
                Phase::Loading { .. } => {
                    if key.code == KeyCode::Esc || ctrl(&key, 'c') {
                        screen.erase();
                        return None;
                    }
                }
                Phase::Failed(_) => {
                    if key.code == KeyCode::Esc || key.code == KeyCode::Enter || ctrl(&key, 'c') {
                        screen.erase();
                        return None;
                    }
                    if ctrl(&key, 'r') {
                        phase = Phase::Loading { retrying: true };
                        loading = Some(Box::pin(cloud::list_sessions()));
                    }
                }
                Phase::Ready => match list_key(&key, &mut window) {
                    ListAction::Cancel => {
                        screen.erase();
                        return None;
                    }
                    ListAction::Choose(index) => {
                        let id = sessions[index].id.clone();
                        phase = Phase::Resuming(index);
                        resuming = Some(Box::pin(async move { cloud::fetch_for_teleport(&id, cwd, |_| {}).await }));
                        break;
                    }
                    ListAction::None => {}
                },
                Phase::Resuming(_) => {}
                Phase::ResumeFailed(_) => {
                    if ctrl(&key, 'c') {
                        screen.erase();
                        return None;
                    }
                }
            }
        }

        let wake = tokio::select! {
            listed = async { loading.as_mut().unwrap().await }, if loading.is_some() => Wake::Listed(listed),
            fetched = async { resuming.as_mut().unwrap().await }, if resuming.is_some() => Wake::Fetched(fetched),
            _ = tokio::time::sleep(TICK) => Wake::Tick,
        };
        match wake {
            Wake::Listed(Ok(listed)) => {
                loading = None;
                sessions = match &repo {
                    Some(repo) => listed.into_iter().filter(|session| session.repo.as_deref() == Some(repo.as_str())).collect(),
                    None => listed,
                };
                window = ListWindow::new(sessions.len());
                phase = Phase::Ready;
            }
            Wake::Listed(Err(failure)) => {
                loading = None;
                phase = Phase::Failed(failure);
            }
            Wake::Fetched(Ok(fetched)) => {
                let cwd = cwd.to_path_buf();
                match tokio::task::spawn_blocking(move || cloud::finish_teleport(fetched, &cwd)).await {
                    Ok(Ok(teleported)) => {
                        screen.erase();
                        return Some(teleported);
                    }
                    Ok(Err(message)) => {
                        resuming = None;
                        phase = Phase::ResumeFailed(message);
                    }
                    Err(error) => {
                        resuming = None;
                        phase = Phase::ResumeFailed(error.to_string());
                    }
                }
            }
            Wake::Fetched(Err(message)) => {
                resuming = None;
                phase = Phase::ResumeFailed(message);
            }
            Wake::Tick => {}
        }
    }
}

const STEPS: [(TeleportStep, &str); 4] = [
    (TeleportStep::Validating, "Validating session"),
    (TeleportStep::FetchingLogs, "Fetching session logs"),
    (TeleportStep::FetchingBranch, "Getting branch info"),
    (TeleportStep::CheckingOut, "Checking out branch"),
];

fn progress_lines(start: Instant, id: &str, current: TeleportStep, theme: &Theme) -> Vec<Line<'static>> {
    const FRAMES: [&str; 4] = ["◐", "◓", "◑", "◒"];
    let frame = FRAMES[(start.elapsed().as_millis() / 100) as usize % FRAMES.len()];
    let claude = Style::default().fg(theme.accent);
    let dim = theme.dim_style();
    let mut lines = vec![
        Line::default(),
        Line::from(vec![Span::raw(" "), Span::styled(format!("{frame} Teleporting session…"), claude.add_modifier(Modifier::BOLD))]),
        Line::default(),
        Line::from(vec![Span::raw(" "), Span::styled(id.to_string(), dim)]),
        Line::default(),
    ];
    for (step, label) in STEPS {
        let (icon, icon_style, label_style) = if step < current {
            ("✔", Style::default().fg(theme.success), Style::default())
        } else if step == current {
            (frame, claude, bold())
        } else {
            ("◯", dim, dim)
        };
        lines.push(Line::from(vec![
            Span::raw("   "),
            Span::styled(icon, icon_style),
            Span::raw(" "),
            Span::styled(label, label_style),
        ]));
    }
    lines.push(Line::default());
    lines
}

pub async fn direct(id: &str, cwd: &Path, theme: &Theme) -> Result<Option<Teleported>, String> {
    cloud::check_session(id, cwd).await?;
    let _ = crossterm::terminal::enable_raw_mode();
    let stashed = ask_to_stash(cwd, theme).await;
    let _ = crossterm::terminal::disable_raw_mode();
    if !stashed {
        return Ok(None);
    }
    let mut screen = InlineScreen::new();
    let start = Instant::now();
    let step = AtomicUsize::new(0);
    let current = |step: &AtomicUsize| STEPS[step.load(Ordering::Relaxed)].0;
    let fetched = {
        let work = cloud::fetch_for_teleport(id, cwd, |next| {
            step.store(STEPS.iter().position(|(known, _)| *known == next).unwrap_or(0), Ordering::Relaxed)
        });
        tokio::pin!(work);
        loop {
            screen.draw(progress_lines(start, id, current(&step), theme));
            tokio::select! {
                fetched = &mut work => break fetched,
                _ = tokio::time::sleep(TICK) => {}
            }
        }
    };
    let fetched = match fetched {
        Ok(fetched) => fetched,
        Err(message) => {
            screen.erase();
            return Err(message);
        }
    };
    step.store(STEPS.len() - 1, Ordering::Relaxed);
    let owned = cwd.to_path_buf();
    let checkout = tokio::task::spawn_blocking(move || cloud::finish_teleport(fetched, &owned));
    tokio::pin!(checkout);
    let teleported = loop {
        screen.draw(progress_lines(start, id, current(&step), theme));
        tokio::select! {
            done = &mut checkout => break done.map_err(|error| error.to_string()).and_then(|result| result),
            _ = tokio::time::sleep(TICK) => {}
        }
    };
    screen.erase();
    teleported.map(Some)
}

pub(crate) enum StashPhase {
    Checking,
    Asking,
    Stashing,
    Failed(String),
}

pub(crate) struct StashDialog {
    pub phase: StashPhase,
    pub intro: Option<String>,
    files: Vec<String>,
    cancel_quits: bool,
    focus: usize,
    start: Instant,
}

pub(crate) enum StashAction {
    Stash,
    Cancel,
    None,
}

impl StashDialog {
    pub(crate) fn new(cancel_quits: bool) -> StashDialog {
        StashDialog { phase: StashPhase::Checking, intro: None, files: Vec::new(), cancel_quits, focus: 0, start: Instant::now() }
    }

    pub(crate) fn listed(&mut self, listed: Result<teleport_stash::Changed, String>) {
        self.phase = match listed {
            Ok(changed) => {
                self.files = changed.all();
                StashPhase::Asking
            }
            Err(error) => {
                crate::skills::debug_log_at("error", &format!("Error getting changed files: {error}"));
                StashPhase::Failed(teleport_stash::LIST_FAILED.to_string())
            }
        };
    }

    pub(crate) fn stashed(&mut self, stashed: Result<bool, String>) -> bool {
        match stashed {
            Ok(true) => {
                self.phase = StashPhase::Asking;
                true
            }
            Ok(false) => {
                self.phase = StashPhase::Failed(teleport_stash::STASH_FAILED.to_string());
                false
            }
            Err(message) => {
                self.phase = StashPhase::Failed(message);
                false
            }
        }
    }

    pub(crate) fn key(&mut self, key: &KeyEvent) -> StashAction {
        let cancel = key.code == KeyCode::Esc || ctrl(key, 'c') || ctrl(key, 'd');
        match self.phase {
            StashPhase::Checking | StashPhase::Failed(_) if cancel || key.code == KeyCode::Char('n') => StashAction::Cancel,
            StashPhase::Asking if cancel => StashAction::Cancel,
            StashPhase::Asking => match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    self.focus = 0;
                    StashAction::None
                }
                KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
                    self.focus = 1;
                    StashAction::None
                }
                _ if ctrl(key, 'p') => {
                    self.focus = 0;
                    StashAction::None
                }
                _ if ctrl(key, 'n') => {
                    self.focus = 1;
                    StashAction::None
                }
                KeyCode::Char('1') => StashAction::Stash,
                KeyCode::Char('2') => StashAction::Cancel,
                KeyCode::Enter if self.focus == 0 => StashAction::Stash,
                KeyCode::Enter => StashAction::Cancel,
                _ => StashAction::None,
            },
            // While the stash runs inside a session, cancelling waits for it
            // (`onCancel: _e`); `--teleport`'s Exit would leave the index
            // locked, so it waits too.
            _ => StashAction::None,
        }
    }

    pub(crate) fn lines(&self, columns: usize, theme: &Theme) -> Vec<Line<'static>> {
        let dim = theme.dim_style();
        let permission = Style::default().fg(theme.suggestion);
        let text_width = columns.saturating_sub(2).max(1);
        let mut lines = vec![
            Line::from(Span::styled("─".repeat(columns.max(1)), permission)),
            Line::from(vec![Span::raw(" "), Span::styled(teleport_stash::TITLE, bold().fg(theme.suggestion))]),
            Line::default(),
        ];
        let push = |lines: &mut Vec<Line<'static>>, text: &str, style: Style| {
            for row in wrap(text, text_width) {
                lines.push(Line::from(vec![Span::raw(" "), Span::styled(row, style)]));
            }
        };
        match &self.phase {
            StashPhase::Checking => lines.push(spinner_row(self.start, "Checking git status…", theme)),
            StashPhase::Failed(message) => push(&mut lines, &format!("✗ {message}"), Style::default().fg(theme.error)),
            StashPhase::Asking | StashPhase::Stashing => {
                if let (Some(intro), StashPhase::Asking, false) = (&self.intro, &self.phase, self.cancel_quits) {
                    push(&mut lines, intro, Style::default());
                    lines.push(Line::default());
                }
                push(&mut lines, "Teleport switches git branches, and these files have changes:", Style::default());
                lines.push(Line::default());
                if self.files.len() > 8 {
                    push(&mut lines, &format!("  {} files changed", self.files.len()), Style::default());
                } else if self.files.is_empty() {
                    push(&mut lines, "  No changes detected", dim);
                } else {
                    for file in &self.files {
                        lines.push(Line::from(vec![Span::raw("   "), Span::raw(truncate(file, text_width.saturating_sub(2)))]));
                    }
                }
                lines.push(Line::default());
                push(&mut lines, "Stash these changes and continue?", Style::default());
                lines.push(Line::default());
                if matches!(self.phase, StashPhase::Stashing) {
                    lines.push(spinner_row(self.start, "Stashing changes…", theme));
                } else {
                    let cancel_label = if self.cancel_quits { "Exit" } else { "Cancel" };
                    for (index, label) in ["Stash changes and continue", cancel_label].into_iter().enumerate() {
                        let focused = index == self.focus;
                        let style = if focused { Style::default().fg(theme.suggestion) } else { Style::default() };
                        lines.push(Line::from(vec![
                            Span::raw(" "),
                            Span::styled(if focused { "❯" } else { " " }, style),
                            Span::raw(" "),
                            Span::styled(format!("{}. {label}", index + 1), style),
                        ]));
                    }
                }
            }
        }
        lines.push(Line::default());
        let guide = match self.phase {
            StashPhase::Stashing if !self.cancel_quits => "Teleport continues when the stash finishes…",
            StashPhase::Asking => "Enter to confirm · Esc to cancel",
            _ => "Esc to cancel",
        };
        lines.push(Line::from(vec![Span::raw(" "), Span::styled(guide, dim.add_modifier(Modifier::ITALIC))]));
        lines
    }
}

async fn ask_to_stash(cwd: &Path, theme: &Theme) -> bool {
    let owned = cwd.to_path_buf();
    if tokio::task::spawn_blocking(move || teleport_stash::checkout_clean(&owned)).await.unwrap_or(true) {
        return true;
    }
    let mut dialog = StashDialog::new(true);
    let mut screen = InlineScreen::new();
    let owned = cwd.to_path_buf();
    let mut listing = Some(tokio::task::spawn_blocking(move || teleport_stash::changed_files(&owned)));
    let mut stashing: Option<tokio::task::JoinHandle<Result<bool, String>>> = None;
    let mut checking: Option<tokio::task::JoinHandle<bool>> = None;
    loop {
        let columns = crossterm::terminal::size().map(|(columns, _)| columns as usize).unwrap_or(80);
        screen.draw(dialog.lines(columns, theme));
        for key in pending_keys() {
            match dialog.key(&key) {
                StashAction::Cancel => {
                    screen.erase();
                    return false;
                }
                StashAction::Stash => {
                    dialog.phase = StashPhase::Stashing;
                    let owned = cwd.to_path_buf();
                    crate::skills::debug_log_at("debug", "Stashing changes before teleport...");
                    stashing = Some(tokio::task::spawn_blocking(move || teleport_stash::stash(&owned, teleport_stash::STASH_MESSAGE)));
                    break;
                }
                StashAction::None => {}
            }
        }
        tokio::select! {
            listed = async { listing.as_mut().unwrap().await }, if listing.is_some() => {
                listing = None;
                dialog.listed(listed.unwrap_or_else(|error| Err(error.to_string())));
            }
            stashed = async { stashing.as_mut().unwrap().await }, if stashing.is_some() => {
                stashing = None;
                if dialog.stashed(stashed.unwrap_or_else(|_| Ok(false))) {
                    crate::skills::debug_log_at("debug", "Successfully stashed changes");
                    let owned = cwd.to_path_buf();
                    checking = Some(tokio::task::spawn_blocking(move || teleport_stash::checkout_clean(&owned)));
                }
            }
            clean = async { checking.as_mut().unwrap().await }, if checking.is_some() => {
                checking = None;
                if clean.unwrap_or(false) {
                    screen.erase();
                    return true;
                }
            }
            _ = tokio::time::sleep(TICK) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_times() {
        let now = chrono::Utc::now();
        assert_eq!(relative_time(Some(now - chrono::Duration::minutes(5)), now), "5m ago");
        assert_eq!(relative_time(Some(now - chrono::Duration::hours(26)), now), "1d ago");
        assert_eq!(relative_time(Some(now + chrono::Duration::hours(11)), now), "in 11h");
        assert_eq!(relative_time(Some(now), now), "0s ago");
    }

    #[test]
    fn window_follows_focus() {
        let mut window = ListWindow { len: 30, focus: 0, from: 0, count: 22 };
        window.previous();
        assert_eq!((window.focus, window.from), (29, 8));
        window.next();
        assert_eq!((window.focus, window.from), (0, 0));
        window.next_page();
        assert_eq!((window.focus, window.from), (22, 1));
        window.previous_page();
        assert_eq!((window.focus, window.from), (0, 0));
        for _ in 0..23 {
            window.next();
        }
        assert_eq!((window.focus, window.from), (23, 2));
    }

    #[test]
    fn titles_truncate_by_width() {
        assert_eq!(truncate("abcdef", 4), "abc…");
        assert_eq!(truncate("abc", 3), "abc");
        assert_eq!(truncate("abc", 1), "…");
    }
}
