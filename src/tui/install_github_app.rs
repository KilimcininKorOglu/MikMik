mod github;
mod token;

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::hints::{self, Declaration, Hint};
use super::markdown::Theme;
use github::{GhCheck, RepoCheck, Runner, SetupError, Warning};

const TITLE: &str = "Install GitHub App";

const WORKFLOWS: [(&str, &str, &str); 2] = [
    ("claude", "@Claude Code", "Tag @claude in issues and PR comments"),
    ("claude-review", "Claude Code Review", "Automated code review on new PRs"),
];

pub(crate) enum Opened {
    System(String),
    Wizard(Box<Wizard>),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Stay,
    Done(String),
}

pub(crate) fn open(cwd: &Path, existing_api_key: Option<String>) -> Opened {
    let runner: Arc<dyn Runner> = Arc::new(github::System { cwd: cwd.to_path_buf() });
    open_with(runner, cwd, existing_api_key, crate::bg_rv::unattended())
}

fn open_with(runner: Arc<dyn Runner>, cwd: &Path, existing_api_key: Option<String>, unattended: bool) -> Opened {
    if unattended {
        let parked = crate::bg_rv::park_needs_input(github::PARK_NEEDS, github::PARK_DETAIL);
        return Opened::System(github::unattended_refusal(parked).to_string());
    }
    if let Some(refusal) = github::host_refusal(runner.as_ref()) {
        return Opened::System(refusal);
    }
    let oauth = github::subscription_token_available();
    Opened::Wizard(Box::new(Wizard::new(runner, cwd, existing_api_key, oauth, crate::bg_rv::unattended)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    CheckGh,
    Warnings,
    ChooseRepo,
    InstallApp,
    SetupActionsPrompt,
    CheckExistingWorkflow,
    CheckExistingSecret,
    ApiKey,
    ConfirmSetup,
    Creating,
    Success,
    Error,
    SelectWorkflows,
    OauthFlow,
}

enum Event {
    Checked(GhCheck, Option<String>),
    Repo(RepoCheck),
    Secret { exists: bool, key: Option<String>, step: Step },
    Progress,
    SetupDone(Result<(), SetupError>),
}

struct Pending {
    api_key: Option<String>,
    secret_name: String,
}

#[derive(Clone, Debug, Default)]
struct Field {
    text: Vec<char>,
    cursor: usize,
}

impl Field {
    fn string(&self) -> String {
        self.text.iter().collect()
    }

    fn set(&mut self, text: &str) {
        self.text = text.chars().collect();
        self.cursor = self.text.len();
    }

    fn with_insert(&self, text: &str) -> Field {
        let mut next = self.clone();
        let chars: Vec<char> = text.chars().filter(|c| !matches!(c, '\r' | '\n')).collect();
        let count = chars.len();
        next.text.splice(next.cursor..next.cursor, chars);
        next.cursor += count;
        next
    }

    fn edited(&self, key: &KeyEvent) -> Option<Field> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let mut next = self.clone();
        match key.code {
            KeyCode::Char(c) if !ctrl && !alt => return Some(self.with_insert(&c.to_string())),
            KeyCode::Backspace if next.cursor > 0 => {
                next.cursor -= 1;
                next.text.remove(next.cursor);
            }
            KeyCode::Delete if next.cursor < next.text.len() => {
                next.text.remove(next.cursor);
            }
            KeyCode::Left => next.cursor = next.cursor.saturating_sub(1),
            KeyCode::Right => next.cursor = (next.cursor + 1).min(next.text.len()),
            KeyCode::Home => next.cursor = 0,
            KeyCode::Char('a') if ctrl => next.cursor = 0,
            KeyCode::End => next.cursor = next.text.len(),
            KeyCode::Char('e') if ctrl => next.cursor = next.text.len(),
            KeyCode::Char('u') if ctrl => {
                next.text.drain(..next.cursor);
                next.cursor = 0;
            }
            KeyCode::Char('k') if ctrl => next.text.truncate(next.cursor),
            KeyCode::Backspace | KeyCode::Delete => {}
            _ => return None,
        }
        Some(next)
    }

    fn spans(&self, placeholder: &str, mask: bool, theme: &Theme) -> Vec<Span<'static>> {
        let reversed = Style::default().add_modifier(Modifier::REVERSED);
        if self.text.is_empty() {
            let mut chars = placeholder.chars();
            let first = chars.next().map_or(" ".to_string(), |c| c.to_string());
            return vec![Span::styled(first, reversed), Span::styled(chars.collect::<String>(), theme.dim_style())];
        }
        let shown: Vec<char> = if mask { vec!['*'; self.text.len()] } else { self.text.clone() };
        let head: String = shown[..self.cursor].iter().collect();
        let (under, tail) = match shown.get(self.cursor) {
            Some(c) => (c.to_string(), shown[self.cursor + 1..].iter().collect::<String>()),
            None => (" ".to_string(), String::new()),
        };
        vec![Span::raw(head), Span::styled(under, reversed), Span::raw(tail)]
    }
}

enum TokenState {
    Starting,
    Waiting { url: String, paste_problem: Option<&'static str> },
    Success { at: Instant, token: String },
    Error { message: String, verbatim: bool, retry: bool },
    AboutToRetry { at: Instant },
}

struct TokenScreen {
    state: TokenState,
    flow: Option<token::Flow>,
    paste_from: Option<Instant>,
    code_received: bool,
    pasted: Field,
    esc_emptied: bool,
    copy: crate::terminal_io::clipboard::CopyFeedback,
}

enum TokenKey {
    Stay,
    Back,
}

impl TokenScreen {
    fn new() -> TokenScreen {
        let mut screen = TokenScreen {
            state: TokenState::Starting,
            flow: None,
            paste_from: None,
            code_received: false,
            pasted: Field::default(),
            esc_emptied: false,
            copy: Default::default(),
        };
        screen.start();
        screen
    }

    fn start(&mut self) {
        self.flow = None;
        self.code_received = false;
        if let Some(message) = github::login_policy_refusal() {
            self.state = TokenState::Error {
                message: format!("{message} This step creates a long-lived Claude.ai subscription token, which this policy does not permit \u{2014} use an API key instead."),
                verbatim: false,
                retry: false,
            };
            return;
        }
        self.state = TokenState::Starting;
        self.flow = Some(token::start());
    }

    fn show_paste(&self) -> bool {
        self.paste_from.is_some_and(|at| Instant::now() >= at)
    }

    fn service(&mut self) -> Option<String> {
        let mut reports = Vec::new();
        if let Some(flow) = self.flow.as_mut() {
            while let Ok(report) = flow.reports.try_recv() {
                reports.push(report);
            }
        }
        for report in reports {
            match report {
                token::Report::Waiting(url) => {
                    let wait = if github::browser_unlikely() { Duration::ZERO } else { Duration::from_secs(3) };
                    self.paste_from = Some(Instant::now() + wait);
                    self.copy.reset();
                    self.state = TokenState::Waiting { url, paste_problem: None };
                }
                token::Report::CodeReceived => self.code_received = true,
                token::Report::Minted(token) => {
                    self.state = TokenState::Success { at: Instant::now() + Duration::from_millis(100), token };
                }
                token::Report::Failed { message, verbatim, retry } => {
                    self.flow = None;
                    crate::skills::debug_log_at("ERROR", &format!("OAuth flow failed in install-github-app: {message}"));
                    self.state = TokenState::Error { message, verbatim, retry };
                }
            }
        }
        match &self.state {
            TokenState::Success { at, token } if Instant::now() >= *at + Duration::from_millis(1000) => return Some(token.clone()),
            TokenState::AboutToRetry { at } if Instant::now() >= *at => {
                self.paste_from = None;
                self.start();
            }
            _ => {}
        }
        None
    }

    fn submit(&mut self) {
        let text = self.pasted.string();
        if text.trim().is_empty() {
            self.pasted = Field::default();
            return;
        }
        match crate::oauth::parse_pasted_code(&text) {
            Err(problem) => {
                self.pasted = Field::default();
                if let TokenState::Waiting { paste_problem, .. } = &mut self.state {
                    *paste_problem = Some(problem);
                }
            }
            Ok((code, _)) => {
                if let Some(flow) = &self.flow {
                    flow.paste_code(code);
                }
            }
        }
    }

    fn key(&mut self, key: KeyEvent) -> TokenKey {
        match &self.state {
            TokenState::Error { retry, .. } => {
                if key.code == KeyCode::Enter && *retry {
                    self.pasted = Field::default();
                    self.state = TokenState::AboutToRetry { at: Instant::now() + Duration::from_millis(500) };
                    TokenKey::Stay
                } else {
                    TokenKey::Back
                }
            }
            TokenState::Waiting { url, .. } if !self.code_received => {
                let url = url.clone();
                if key.code == KeyCode::Esc {
                    if !self.pasted.text.is_empty() {
                        self.pasted = Field::default();
                        self.esc_emptied = true;
                        return TokenKey::Stay;
                    }
                    return TokenKey::Back;
                }
                if !self.show_paste() {
                    return TokenKey::Stay;
                }
                if key.code == KeyCode::Enter {
                    self.esc_emptied = false;
                    self.submit();
                    return TokenKey::Stay;
                }
                if let Some(next) = self.pasted.edited(&key) {
                    self.esc_emptied = false;
                    self.pasted = next;
                    self.after_edit(&url);
                }
                TokenKey::Stay
            }
            _ => TokenKey::Stay,
        }
    }

    fn after_edit(&mut self, url: &str) {
        if crate::terminal_io::clipboard::is_copy_keys(&self.pasted.string()) {
            self.pasted = Field::default();
            let _ = self.copy.copy(&crate::oauth::sign_in_link(url));
        }
    }

    fn paste(&mut self, text: &str) {
        if let TokenState::Waiting { url, .. } = &self.state {
            if self.show_paste() && !self.code_received {
                let url = url.clone();
                self.pasted = self.pasted.with_insert(text);
                self.esc_emptied = false;
                self.after_edit(&url);
            }
        }
    }

    fn lines(&self, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let mut out = Vec::new();
        let inner = width.max(1);
        if !matches!(self.state, TokenState::Success { .. }) {
            out.push(Line::from(Span::styled("Create authentication token", Style::default().add_modifier(Modifier::BOLD))));
            out.push(Line::from(Span::styled("Creating a long-lived token for GitHub Actions", theme.dim_style())));
            out.push(Line::default());
        }
        let mut group = Group::new(inner, "");
        match &self.state {
            TokenState::Starting => group.spinner("Starting sign-in\u{2026}", theme),
            TokenState::AboutToRetry { .. } => group.spinner("Retrying\u{2026}", theme),
            TokenState::Success { .. } => {
                group.status(Status::Success, "Authentication token created", Some("Using token for GitHub Actions setup\u{2026}"), theme)
            }
            TokenState::Error { message, verbatim, retry } => {
                let text = if *verbatim { message.clone() } else { format!("OAuth error: {message}") };
                group.status(Status::Error, &text, None, theme);
                group.gap();
                let hint = if *retry {
                    "Press Enter to try again, or any other key to cancel"
                } else {
                    "Press any key to return to API key selection"
                };
                group.text(hint, theme.dim_style());
            }
            TokenState::Waiting { url, paste_problem } => {
                let show = self.show_paste();
                if !show {
                    group.spinner("Opening browser to sign in with your Claude account\u{2026}", theme);
                } else {
                    let via = self.copy.via();
                    let mut lead = vec![Span::raw("Browser didn't open? Use the URL below to sign in ")];
                    match via {
                        Some(crate::terminal_io::clipboard::CopyPath::Native) => {
                            lead.push(Span::styled("(Copied!)", Style::default().fg(theme.success)))
                        }
                        None => lead.push(Span::styled("(c to copy)", theme.dim_style())),
                        Some(_) => {}
                    }
                    group.push(Line::from(lead));
                    if let Some(note) = via.and_then(|via| via.url_note("URL")) {
                        group.text(&note, theme.dim_style());
                    }
                    group.gap();
                    for row in super::misc_panels::wrap(&crate::oauth::sign_in_link(url), inner) {
                        group.push(Line::from(Span::styled(row, theme.dim_style())));
                    }
                    group.gap();
                    group.push(Line::from("Paste code here if prompted"));
                    let mut row = vec![Span::styled(">", theme.dim_style()), Span::raw(" ")];
                    row.extend(self.pasted.spans("", true, theme));
                    group.push(Line::from(row));
                    let has_text = !self.pasted.text.is_empty() && !crate::terminal_io::clipboard::is_copy_keys(&self.pasted.string());
                    if let (Some(problem), false, false) = (paste_problem, has_text, self.code_received) {
                        group.text(problem, Style::default().fg(theme.error));
                    }
                }
                if !self.code_received {
                    group.gap();
                    let has_text = !self.pasted.text.is_empty() && !crate::terminal_io::clipboard::is_copy_keys(&self.pasted.string());
                    let chord = crate::keybindings::hint_chord("confirm:no", "Confirmation").unwrap_or_else(|| "Esc".into());
                    let chord = if self.esc_emptied && !has_text { format!("{chord} {chord}") } else { chord };
                    let verb = if has_text { "clear" } else { "go back" };
                    group.text(&format!("{chord} to {verb}"), theme.dim_style());
                }
            }
        }
        out.extend(group.rows);
        out
    }
}

#[derive(Clone, Copy)]
enum Status {
    Success,
    Error,
    Warning,
}

struct Group {
    rows: Vec<Line<'static>>,
    width: usize,
    indent: &'static str,
}

impl Group {
    fn new(width: usize, indent: &'static str) -> Group {
        Group { rows: Vec::new(), width: width.max(1), indent }
    }

    fn push(&mut self, mut line: Line<'static>) {
        if !self.indent.is_empty() {
            line.spans.insert(0, Span::raw(self.indent));
        }
        self.rows.push(line);
    }

    fn gap(&mut self) {
        self.rows.push(Line::default());
    }

    fn text(&mut self, text: &str, style: Style) {
        for row in super::misc_panels::wrap(text, self.width) {
            self.push(Line::from(Span::styled(row, style)));
        }
    }

    fn bold_text(&mut self, before: &str, bold: &str, after: &str) {
        let joined = format!("{before}{bold}{after}");
        let bold_start = before.chars().count();
        let bold_end = bold_start + bold.chars().count();
        let mut seen = 0;
        for row in super::misc_panels::wrap(&joined, self.width) {
            let mut spans = Vec::new();
            let (mut plain, mut strong) = (String::new(), String::new());
            for c in row.chars() {
                let inside = seen >= bold_start && seen < bold_end;
                if inside {
                    if !plain.is_empty() {
                        spans.push(Span::raw(std::mem::take(&mut plain)));
                    }
                    strong.push(c);
                } else {
                    if !strong.is_empty() {
                        spans.push(Span::styled(std::mem::take(&mut strong), Style::default().add_modifier(Modifier::BOLD)));
                    }
                    plain.push(c);
                }
                seen += 1;
            }
            if !strong.is_empty() {
                spans.push(Span::styled(strong, Style::default().add_modifier(Modifier::BOLD)));
            }
            if !plain.is_empty() {
                spans.push(Span::raw(plain));
            }
            if joined.chars().nth(seen) == Some(' ') {
                seen += 1;
            }
            self.push(Line::from(spans));
        }
    }

    fn spinner(&mut self, message: &str, theme: &Theme) {
        self.push(Line::from(vec![Span::styled(super::mcp_panel::spinner_frame(), Style::default().fg(theme.text)), Span::raw(" "), Span::raw(message.to_string())]));
    }

    fn status(&mut self, status: Status, text: &str, detail: Option<&str>, theme: &Theme) {
        let (icon, color) = match status {
            Status::Success => ("\u{2714}", theme.success),
            Status::Error => ("\u{2718}", theme.error),
            Status::Warning => ("\u{26a0}", theme.warning),
        };
        let style = Style::default().fg(color);
        let cap = self.width.saturating_sub(2).max(1);
        for (index, row) in super::misc_panels::wrap(text, cap).into_iter().enumerate() {
            let lead = if index == 0 { Span::styled(format!("{icon} "), style) } else { Span::raw("  ") };
            self.push(Line::from(vec![lead, Span::styled(row, style)]));
        }
        if let Some(detail) = detail {
            for row in super::misc_panels::wrap(detail, cap) {
                self.push(Line::from(vec![Span::raw("  "), Span::styled(row, theme.dim_style())]));
            }
        }
    }

    fn bullet(&mut self, text: &str, style: Style, pad: usize) {
        let cap = self.width.saturating_sub(2 + pad).max(1);
        for (index, row) in super::misc_panels::wrap(text, cap).into_iter().enumerate() {
            let lead = if index == 0 { format!("{}\u{25cf} ", " ".repeat(pad)) } else { " ".repeat(pad + 2) };
            self.push(Line::from(vec![Span::styled(lead, style), Span::styled(row, style)]));
        }
    }

    fn learn_more(&mut self, url: &str, theme: &Theme) {
        self.text(&format!("Learn more: {url}"), theme.dim_style());
    }

    fn field(&mut self, field: &Field, placeholder: &str, mask: bool, note: Option<(&str, bool)>, theme: &Theme) {
        let mut row = vec![Span::styled(">", theme.dim_style()), Span::raw(" ")];
        row.extend(field.spans(placeholder, mask, theme));
        self.push(Line::from(row));
        match note {
            Some((text, true)) => self.text(text, Style::default().fg(theme.error)),
            Some((text, false)) => self.text(text, theme.dim_style()),
            None => {}
        }
    }

    fn progress(&mut self, label: &str, state: std::cmp::Ordering, theme: &Theme) {
        let (icon, icon_style, label_style, running) = match state {
            std::cmp::Ordering::Less => ("\u{2714}".to_string(), Style::default().fg(theme.success), Style::default(), false),
            std::cmp::Ordering::Equal => (super::mcp_panel::spinner_frame().to_string(), Style::default().fg(theme.text), Style::default(), true),
            std::cmp::Ordering::Greater => ("\u{25ef}".to_string(), theme.dim_style(), theme.dim_style(), false),
        };
        let mut spans = vec![Span::raw("  "), Span::styled(format!("{icon} "), icon_style), Span::styled(label.to_string(), label_style)];
        if running {
            spans.push(Span::raw("\u{2026}"));
        }
        self.push(Line::from(spans));
    }
}

struct Row<'a> {
    label: &'a str,
    input: Option<(&'a Field, &'a str)>,
    description: Option<&'a str>,
}

impl<'a> Row<'a> {
    fn plain(label: &'a str) -> Row<'a> {
        Row { label, input: None, description: None }
    }
}

fn select_rows(group: &mut Group, rows: &[Row], focus: usize, indexes: bool, theme: &Theme) {
    let accent = Style::default().fg(theme.suggestion);
    for (index, row) in rows.iter().enumerate() {
        let focused = index == focus;
        let mut spans = vec![if focused { Span::styled("\u{276f}", accent) } else { Span::raw(" ") }, Span::raw(" ")];
        if indexes {
            spans.push(Span::styled(format!("{}. ", index + 1), theme.dim_style()));
        }
        match row.input {
            Some((field, placeholder)) if focused => {
                spans.push(Span::styled(format!("{}: ", row.label), accent));
                spans.extend(field.spans(placeholder, false, theme));
            }
            Some((field, _)) if !field.text.is_empty() => spans.push(Span::raw(format!("{}: {}", row.label, field.string()))),
            _ => spans.push(Span::styled(row.label.to_string(), if focused { accent } else { Style::default() })),
        }
        group.push(Line::from(spans));
        if let Some(description) = row.description {
            group.push(Line::from(vec![Span::raw("    "), Span::styled(description.to_string(), theme.dim_style())]));
        }
    }
}

pub(crate) struct Wizard {
    runner: Arc<dyn Runner>,
    cwd: std::path::PathBuf,
    existing_api_key: Option<String>,
    oauth_available: bool,
    unattended: fn() -> bool,
    cancelled: Arc<AtomicBool>,
    sender: mpsc::Sender<Event>,
    events: mpsc::Receiver<Event>,
    setup_running: bool,
    step: Step,
    selected_repo: String,
    current_repo: String,
    use_current_repo: bool,
    typed_repo: Field,
    api_key: Field,
    install_step: usize,
    error: Option<String>,
    error_reason: Option<String>,
    error_instructions: Vec<String>,
    warnings: Vec<Warning>,
    secret_exists: bool,
    secret_name: String,
    typed_secret: Field,
    use_existing_secret: bool,
    workflow_exists: bool,
    selected_workflows: Vec<String>,
    oauth_token: bool,
    oauth_option: bool,
    skip_workflow: Option<bool>,
    pending: Option<Pending>,
    checking_secret: bool,
    stop_requested: bool,
    app_only: bool,
    focus: usize,
    missing: bool,
    token: Option<TokenScreen>,
}

impl Wizard {
    fn new(runner: Arc<dyn Runner>, cwd: &Path, existing_api_key: Option<String>, oauth_available: bool, unattended: fn() -> bool) -> Wizard {
        let (sender, events) = mpsc::channel();
        let wizard = Wizard {
            runner,
            cwd: cwd.to_path_buf(),
            existing_api_key,
            oauth_available,
            unattended,
            cancelled: Arc::new(AtomicBool::new(false)),
            sender,
            events,
            setup_running: false,
            step: Step::CheckGh,
            selected_repo: String::new(),
            current_repo: String::new(),
            use_current_repo: false,
            typed_repo: Field::default(),
            api_key: Field::default(),
            install_step: 0,
            error: None,
            error_reason: None,
            error_instructions: Vec::new(),
            warnings: Vec::new(),
            secret_exists: false,
            secret_name: github::DEFAULT_SECRET.into(),
            typed_secret: Field::default(),
            use_existing_secret: true,
            workflow_exists: false,
            selected_workflows: vec!["claude".into(), "claude-review".into()],
            oauth_token: false,
            oauth_option: oauth_available,
            skip_workflow: None,
            pending: None,
            checking_secret: false,
            stop_requested: false,
            app_only: false,
            focus: 0,
            missing: false,
            token: None,
        };
        wizard.check_gh();
        wizard
    }

    fn spawn(&self, work: impl FnOnce(&dyn Runner) -> Event + Send + 'static) {
        let runner = self.runner.clone();
        let sender = self.sender.clone();
        std::thread::spawn(move || {
            let _ = sender.send(work(runner.as_ref()));
        });
    }

    fn check_gh(&self) {
        let cwd = self.cwd.clone();
        self.spawn(move |runner| Event::Checked(github::check_gh(runner), github::current_repo(&cwd)));
    }

    fn set_step(&mut self, step: Step) {
        self.step = step;
        self.missing = false;
        self.focus = match step {
            Step::ChooseRepo => usize::from(!self.use_current_repo),
            Step::CheckExistingSecret => usize::from(!self.use_existing_secret),
            Step::ApiKey => usize::from(!self.oauth_option),
            _ => 0,
        };
    }

    fn set_error(&mut self, error: String, reason: &str, instructions: Vec<String>) {
        self.error = Some(error);
        self.error_reason = Some(reason.to_string());
        self.error_instructions = instructions;
        self.set_step(Step::Error);
    }

    fn cancel(&mut self) -> Outcome {
        if self.cancelled.swap(true, Ordering::SeqCst) {
            return Outcome::Stay;
        }
        if self.step == Step::Creating {
            self.stop_requested = true;
            return Outcome::Stay;
        }
        Outcome::Done("Installation cancelled".into())
    }

    fn close(&self) -> Outcome {
        Outcome::Done(if self.step == Step::Success {
            if self.app_only { "GitHub App installed".into() } else { "GitHub Actions set up".into() }
        } else if let Some(error) = &self.error {
            format!("Couldn't install GitHub App: {error}\nFor manual setup instructions, see: {}", github::SETUP_DOCS)
        } else {
            format!("Couldn't install GitHub App\nFor manual setup instructions, see: {}", github::SETUP_DOCS)
        })
    }

    fn open_app(&self) {
        if self.cancelled.load(Ordering::SeqCst) {
            return;
        }
        let runner = self.runner.clone();
        std::thread::spawn(move || {
            runner.open(github::APP_URL);
        });
    }

    fn api_key_or_existing(&self) -> Option<String> {
        let typed = self.api_key.string();
        if typed.is_empty() { self.existing_api_key.clone() } else { Some(typed) }
    }

    fn advance(&mut self) {
        match self.step {
            Step::Warnings => {
                if self.selected_repo.is_empty() {
                    self.set_step(Step::ChooseRepo);
                    return;
                }
                self.set_step(Step::InstallApp);
                self.open_app();
            }
            Step::ChooseRepo => {
                let repo = if self.use_current_repo { self.current_repo.clone() } else { self.typed_repo.string().trim().to_string() };
                if repo.trim().is_empty() {
                    return;
                }
                self.spawn(move |runner| Event::Repo(github::check_repo(runner, &repo)));
            }
            Step::InstallApp => self.set_step(Step::SetupActionsPrompt),
            Step::CheckExistingSecret => {
                let typed = self.typed_secret.string();
                if !self.use_existing_secret && typed.is_empty() {
                    return;
                }
                if self.use_existing_secret {
                    let name = self.secret_name.clone();
                    self.pend(None, name);
                } else {
                    self.secret_name = typed.clone();
                    let key = self.api_key_or_existing();
                    self.pend(key, typed);
                }
            }
            Step::ApiKey => {
                if self.oauth_option {
                    return;
                }
                let key = self.api_key.string();
                if key.is_empty() {
                    return;
                }
                self.check_secret(Some(key));
            }
            _ => {}
        }
    }

    fn pend(&mut self, api_key: Option<String>, secret_name: String) {
        if api_key.is_none() && self.skip_workflow == Some(true) {
            self.start_setup(None, secret_name);
        } else if !self.setup_running && !self.cancelled.load(Ordering::SeqCst) {
            self.pending = Some(Pending { api_key, secret_name });
            self.set_step(Step::ConfirmSetup);
        }
    }

    fn check_secret(&mut self, key: Option<String>) {
        self.checking_secret = true;
        let repo = self.selected_repo.clone();
        let step = self.step;
        self.spawn(move |runner| Event::Secret { exists: github::default_secret_exists(runner, &repo), key, step });
    }

    fn start_setup(&mut self, api_key: Option<String>, secret_name: String) {
        if self.setup_running || self.cancelled.load(Ordering::SeqCst) {
            return;
        }
        if (self.unattended)() {
            self.error = Some(github::UNATTENDED_ERROR.into());
            self.error_reason = Some(github::UNATTENDED_REASON.into());
            self.error_instructions = Vec::new();
            self.set_step(Step::Error);
            return;
        }
        self.setup_running = true;
        self.install_step = 0;
        self.set_step(Step::Creating);
        let repo = self.selected_repo.clone();
        let skip = self.skip_workflow == Some(true);
        let workflows = self.selected_workflows.clone();
        let oauth = self.oauth_token;
        let cancelled = self.cancelled.clone();
        let runner = self.runner.clone();
        let sender = self.sender.clone();
        std::thread::spawn(move || {
            let progress = sender.clone();
            let setup = github::Setup {
                repo: &repo,
                secret_value: api_key.as_deref(),
                secret_name: &secret_name,
                skip_workflow: skip,
                workflows: &workflows,
                oauth_token: oauth,
            };
            let now = chrono::Utc::now().timestamp_millis();
            let result = github::run_setup(runner.as_ref(), &setup, now, &cancelled, &mut || {
                let _ = progress.send(Event::Progress);
            });
            if let Err(github::SetupError::Failed(message)) = &result {
                if message.starts_with("Couldn't ") {
                    crate::skills::debug_log_at("ERROR", &format!("GitHub Actions setup failed: {message}"));
                }
            }
            let _ = sender.send(Event::SetupDone(result));
        });
    }

    fn setup_actions(&mut self, skip: bool) {
        if skip {
            self.app_only = true;
            self.set_step(Step::Success);
        } else if self.workflow_exists {
            self.set_step(Step::CheckExistingWorkflow);
        } else {
            self.set_step(Step::SelectWorkflows);
        }
    }

    fn workflow_action(&mut self, skip: bool) {
        self.skip_workflow = Some(skip);
        self.selected_workflows = vec!["claude".into()];
        match self.existing_api_key.clone() {
            Some(key) => self.check_secret(Some(key)),
            None => self.set_step(Step::ApiKey),
        }
    }

    fn start_token(&mut self) {
        if (self.unattended)() {
            self.error = Some(github::UNATTENDED_ERROR.into());
            self.error_reason = Some(github::UNATTENDED_REASON.into());
            self.error_instructions = Vec::new();
            self.set_step(Step::Error);
            return;
        }
        self.token = Some(TokenScreen::new());
        self.set_step(Step::OauthFlow);
    }

    fn token_minted(&mut self, token: String) {
        self.token = None;
        self.api_key.set(&token);
        self.secret_name = github::OAUTH_SECRET.into();
        self.oauth_token = true;
        self.pending = Some(Pending { api_key: Some(token), secret_name: github::OAUTH_SECRET.into() });
        self.set_step(Step::ConfirmSetup);
    }

    pub(crate) fn service(&mut self) -> Outcome {
        if let Some(screen) = self.token.as_mut() {
            if let Some(token) = screen.service() {
                self.token_minted(token);
            }
        }
        while let Ok(event) = self.events.try_recv() {
            if let Outcome::Done(text) = self.apply(event) {
                return Outcome::Done(text);
            }
        }
        Outcome::Stay
    }

    fn apply(&mut self, event: Event) -> Outcome {
        match event {
            Event::Checked(GhCheck::MissingScopes(missing), _) => {
                let (error, reason, instructions) = github::missing_scopes_error(&missing);
                self.set_error(error, reason, instructions);
            }
            Event::Checked(GhCheck::Ready(warnings), current) => {
                let current = current.unwrap_or_default();
                self.selected_repo = current.clone();
                self.use_current_repo = !current.is_empty();
                self.current_repo = current;
                let next = if warnings.is_empty() { Step::ChooseRepo } else { Step::Warnings };
                self.warnings = warnings;
                self.set_step(next);
            }
            Event::Repo(checked) => {
                self.selected_repo = checked.repo;
                self.workflow_exists = checked.workflow_exists;
                if checked.warnings.is_empty() {
                    self.set_step(Step::InstallApp);
                    self.open_app();
                } else {
                    self.warnings = checked.warnings;
                    self.set_step(Step::Warnings);
                }
            }
            Event::Secret { exists, key, step } => {
                let was_checking = std::mem::replace(&mut self.checking_secret, false);
                if self.cancelled.load(Ordering::SeqCst) || self.step != step || !was_checking {
                    return Outcome::Stay;
                }
                if exists {
                    self.secret_exists = true;
                    self.set_step(Step::CheckExistingSecret);
                } else {
                    let name = self.secret_name.clone();
                    self.pend(key, name);
                }
            }
            Event::Progress => self.install_step += 1,
            Event::SetupDone(result) => {
                self.setup_running = false;
                match result {
                    Ok(()) => self.set_step(Step::Success),
                    Err(SetupError::Cancelled(done)) => return Outcome::Done(github::cancelled_text(&self.selected_repo, &done)),
                    Err(SetupError::Failed(message)) => {
                        let (error, reason, instructions) = github::setup_failure(&message);
                        self.set_error(error, reason, instructions);
                    }
                }
            }
        }
        Outcome::Stay
    }

    fn escape(&mut self) -> Outcome {
        match self.step {
            Step::Success | Step::Error => self.close(),
            Step::SelectWorkflows => {
                self.checking_secret = false;
                self.set_step(Step::SetupActionsPrompt);
                Outcome::Stay
            }
            Step::ApiKey if self.go_back_to_options() => {
                self.oauth_option = true;
                self.missing = false;
                Outcome::Stay
            }
            _ => self.cancel(),
        }
    }

    fn go_back_to_options(&self) -> bool {
        self.step == Step::ApiKey && !self.checking_secret && !self.oauth_option && self.oauth_available
    }

    fn list(&self) -> Option<(usize, Option<usize>, bool)> {
        match self.step {
            Step::ChooseRepo if !self.current_repo.is_empty() => Some((2, Some(1), true)),
            Step::SetupActionsPrompt | Step::CheckExistingWorkflow => Some((2, None, true)),
            Step::CheckExistingSecret => Some((2, Some(1), true)),
            Step::ApiKey if self.oauth_option && self.oauth_available => Some((2, None, false)),
            Step::ConfirmSetup => Some((2, None, false)),
            _ => None,
        }
    }

    fn focused(&mut self, index: usize) {
        self.focus = index;
        match self.step {
            Step::ChooseRepo => {
                self.use_current_repo = index == 0;
                self.missing = false;
            }
            Step::CheckExistingSecret => {
                self.use_existing_secret = index == 0;
                self.missing = false;
            }
            _ => {}
        }
    }

    fn pick(&mut self, index: usize) -> Outcome {
        match self.step {
            Step::ChooseRepo => {
                self.use_current_repo = index == 0;
                if index == 0 {
                    self.advance();
                } else if self.typed_repo.string().trim().is_empty() {
                    self.missing = true;
                } else {
                    self.advance();
                }
            }
            Step::SetupActionsPrompt => self.setup_actions(index == 1),
            Step::CheckExistingWorkflow => self.workflow_action(index == 1),
            Step::CheckExistingSecret => {
                self.use_existing_secret = index == 0;
                self.missing = index == 1 && self.typed_secret.text.is_empty();
                self.advance();
            }
            Step::ApiKey => {
                if index == 0 {
                    self.start_token();
                } else {
                    self.oauth_option = false;
                    self.missing = false;
                }
            }
            Step::ConfirmSetup => {
                if index == 0 {
                    return self.cancel();
                }
                if let Some(pending) = self.pending.take() {
                    self.start_setup(pending.api_key, pending.secret_name);
                }
            }
            _ => {}
        }
        Outcome::Stay
    }

    fn edit_row(&mut self, edited: Field) {
        match self.step {
            Step::ChooseRepo => {
                self.typed_repo = edited;
                self.missing = false;
            }
            Step::CheckExistingSecret => {
                if github::secret_name_ok(&edited.string()) {
                    self.typed_secret = edited;
                    self.missing = false;
                }
            }
            _ => {}
        }
    }

    pub(crate) fn key(&mut self, key: KeyEvent) -> Outcome {
        if self.step == Step::OauthFlow {
            if let Some(screen) = self.token.as_mut() {
                if let TokenKey::Back = screen.key(key) {
                    self.token = None;
                    self.set_step(Step::ApiKey);
                }
            }
            return Outcome::Stay;
        }
        if key.code == KeyCode::Esc {
            return self.escape();
        }
        let plain = !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);
        if let Some((count, input, numbers)) = self.list() {
            let on_input = input == Some(self.focus);
            match key.code {
                KeyCode::Up => {
                    self.focused((self.focus + count - 1) % count);
                    return Outcome::Stay;
                }
                KeyCode::Down | KeyCode::Tab => {
                    self.focused((self.focus + 1) % count);
                    return Outcome::Stay;
                }
                KeyCode::Enter => return self.pick(self.focus),
                KeyCode::Char(c) if plain && numbers && !on_input && c.to_digit(10).is_some_and(|n| n >= 1 && n as usize <= count) => {
                    let index = c.to_digit(10).unwrap_or(1) as usize - 1;
                    self.focused(index);
                    return self.pick(index);
                }
                _ => {}
            }
            if on_input {
                let field = if self.step == Step::ChooseRepo { &self.typed_repo } else { &self.typed_secret };
                if let Some(edited) = field.edited(&key) {
                    self.edit_row(edited);
                }
            } else if self.step == Step::ApiKey && self.focus == 1 && plain {
                if let KeyCode::Char(c) = key.code {
                    self.oauth_option = false;
                    self.missing = false;
                    self.api_key.set(c.to_string().trim());
                }
            }
            return Outcome::Stay;
        }
        match self.step {
            Step::Warnings | Step::InstallApp if key.code == KeyCode::Enter => self.advance(),
            Step::Success | Step::Error if key.code == KeyCode::Enter => return self.close(),
            Step::ChooseRepo => {
                if key.code == KeyCode::Enter {
                    if self.typed_repo.string().trim().is_empty() {
                        self.missing = true;
                    } else {
                        self.advance();
                    }
                } else if let Some(edited) = self.typed_repo.edited(&key) {
                    self.typed_repo = edited;
                    self.missing = false;
                }
            }
            Step::ApiKey => {
                if key.code == KeyCode::Enter {
                    self.missing = self.api_key.text.is_empty();
                    self.advance();
                } else if let Some(edited) = self.api_key.edited(&key) {
                    self.api_key = edited;
                    self.missing = false;
                }
            }
            Step::SelectWorkflows => match key.code {
                KeyCode::Up => self.focus = (self.focus + WORKFLOWS.len() - 1) % WORKFLOWS.len(),
                KeyCode::Down | KeyCode::Tab => self.focus = (self.focus + 1) % WORKFLOWS.len(),
                KeyCode::Char(' ' | '\u{3000}') => {
                    if self.checking_secret {
                        return Outcome::Stay;
                    }
                    let value = WORKFLOWS[self.focus].0.to_string();
                    let mut next: Vec<String> = WORKFLOWS
                        .iter()
                        .map(|(name, _, _)| name.to_string())
                        .filter(|name| (*name == value) != self.selected_workflows.contains(name))
                        .collect();
                    next.dedup();
                    self.selected_workflows = next;
                    self.missing = false;
                }
                KeyCode::Enter => {
                    if self.selected_workflows.is_empty() {
                        self.missing = true;
                    } else {
                        match self.existing_api_key.clone() {
                            Some(key) => self.check_secret(Some(key)),
                            None => self.set_step(Step::ApiKey),
                        }
                    }
                }
                _ => {}
            },
            _ => {}
        }
        Outcome::Stay
    }

    pub(crate) fn paste(&mut self, text: &str) {
        match self.step {
            Step::OauthFlow => {
                if let Some(screen) = self.token.as_mut() {
                    screen.paste(text);
                }
            }
            Step::ChooseRepo => {
                if !self.current_repo.is_empty() && self.focus == 0 {
                    self.focused(1);
                }
                let edited = self.typed_repo.with_insert(text);
                self.edit_row(edited);
            }
            Step::CheckExistingSecret if self.focus == 1 => {
                let edited = self.typed_secret.with_insert(text);
                self.edit_row(edited);
            }
            Step::ApiKey if !self.checking_secret => {
                self.oauth_option = false;
                self.missing = false;
                self.api_key.set(text.trim());
            }
            _ => {}
        }
    }

    fn subtitle(&self) -> Option<&'static str> {
        Some(match self.step {
            Step::Warnings => "setup warnings",
            Step::ChooseRepo => "repository",
            Step::InstallApp => "app installation",
            Step::SetupActionsPrompt => "GitHub Actions",
            Step::CheckExistingWorkflow => "existing workflow",
            Step::CheckExistingSecret => "existing secret",
            Step::ApiKey => "API key",
            Step::ConfirmSetup => "last check",
            Step::Creating => "GitHub Actions workflow",
            Step::SelectWorkflows => "workflows",
            Step::CheckGh | Step::Success | Step::Error | Step::OauthFlow => return None,
        })
    }

    fn secret_kind(&self) -> &'static str {
        if self.oauth_token { "token" } else { "API key" }
    }

    fn body(&self, group: &mut Group, theme: &Theme) -> Vec<Declaration> {
        let mut inside = Vec::new();
        let dim = theme.dim_style();
        match self.step {
            Step::CheckGh => {
                group.spinner("Checking GitHub CLI installation\u{2026}", theme);
                inside.push(Declaration::inside(Vec::new()));
            }
            Step::Warnings => {
                for warning in &self.warnings {
                    group.status(Status::Warning, &warning.title, Some(&warning.message), theme);
                    for line in &warning.instructions {
                        group.bullet(line, dim, 2);
                    }
                    group.gap();
                }
                group.text("You can continue anyway, or cancel and fix these first.", Style::default());
                group.gap();
                group.learn_more(github::SETUP_DOCS, theme);
            }
            Step::ChooseRepo if self.current_repo.is_empty() => {
                let note = if self.missing {
                    ("Enter a repository name to continue", true)
                } else {
                    ("A https://github.com/owner/repo address works too", false)
                };
                group.field(&self.typed_repo, "owner/repo", false, Some(note), theme);
            }
            Step::ChooseRepo => {
                let current = format!("Use current repository: {}", self.current_repo);
                let rows = [Row::plain(&current), Row { label: "Another repository", input: Some((&self.typed_repo, "owner/repo")), description: None }];
                select_rows(group, &rows, self.focus, true, theme);
                if self.missing {
                    group.gap();
                    group.status(Status::Error, "Enter a repository name to continue", None, theme);
                }
                inside.push(hints::list_select(2));
            }
            Step::InstallApp => {
                group.bold_text(
                    "In your browser, install the Claude GitHub App and grant it access to ",
                    &self.selected_repo,
                    ". Continue here once the app is installed.",
                );
                group.gap();
                group.text(&format!("If your browser didn't open, visit {}", github::APP_URL), Style::default());
                group.gap();
                group.learn_more(github::SETUP_DOCS, theme);
            }
            Step::SetupActionsPrompt => {
                group.text(
                    "With the app installed, you can also set up GitHub Actions workflows so Claude responds to @claude mentions in issues and PRs.",
                    Style::default(),
                );
                group.gap();
                select_rows(group, &[Row::plain("Set up GitHub Actions workflows"), Row::plain("Not now")], self.focus, true, theme);
                inside.push(hints::list_select(2));
            }
            Step::CheckExistingWorkflow => {
                group.bold_text("", &self.selected_repo, " already has a Claude workflow at .github/workflows/claude.yml.");
                group.gap();
                let rows = [Row::plain("Update workflow file with latest version"), Row::plain("Skip workflow update (configure secrets only)")];
                select_rows(group, &rows, self.focus, true, theme);
                group.gap();
                group.learn_more(github::CLAUDE_EXAMPLE_URL, theme);
                inside.push(hints::list_select(2));
            }
            Step::CheckExistingSecret => {
                group.status(Status::Warning, "ANTHROPIC_API_KEY already exists in repository secrets", None, theme);
                group.gap();
                let rows = [Row::plain("Use the existing API key"), Row { label: "New secret name", input: Some((&self.typed_secret, "CLAUDE_API_KEY")), description: None }];
                select_rows(group, &rows, self.focus, true, theme);
                if self.missing {
                    group.gap();
                    group.status(Status::Error, "Enter a secret name to continue", None, theme);
                } else if !self.use_existing_secret {
                    group.gap();
                    group.text("A name takes letters, numbers and underscores", dim);
                }
                inside.push(hints::list_select(2));
            }
            Step::ApiKey => {
                if self.oauth_option && self.oauth_available {
                    let rows = [Row::plain("Create a long-lived token with your Claude subscription"), Row::plain("Enter a new API key")];
                    select_rows(group, &rows, self.focus, false, theme);
                    inside.push(hints::list_select(2));
                } else {
                    let note = if self.missing { ("Enter an API key to continue", true) } else { (github::API_KEY_HINT, false) };
                    group.field(&self.api_key, "sk-ant\u{2026}", true, Some(note), theme);
                }
                if self.checking_secret {
                    group.gap();
                    group.spinner("Checking for an existing ANTHROPIC_API_KEY secret\u{2026}", theme);
                    inside.push(Declaration::inside(Vec::new()));
                }
            }
            Step::ConfirmSetup => {
                group.bold_text("Make these changes to ", &self.selected_repo, "?");
                let workflows: Vec<&str> = if self.skip_workflow == Some(true) {
                    Vec::new()
                } else {
                    WORKFLOWS.iter().filter(|(name, _, _)| self.selected_workflows.iter().any(|picked| picked == name)).map(|(_, label, _)| *label).collect()
                };
                if !workflows.is_empty() {
                    let noun = if workflows.len() == 1 { "workflow" } else { "workflows" };
                    group.bullet(&format!("Push a branch with the {} {noun}", workflows.join(" and ")), Style::default(), 0);
                }
                if let Some(pending) = self.pending.as_ref().filter(|pending| pending.api_key.is_some()) {
                    group.bullet(
                        &format!("Save your {} as the secret {}, replacing any secret of that name", self.secret_kind(), pending.secret_name),
                        Style::default(),
                        0,
                    );
                }
                group.gap();
                select_rows(group, &[Row::plain("No, cancel"), Row::plain("Yes, make these changes")], self.focus, false, theme);
                inside.push(hints::list_select(2));
            }
            Step::Creating => {
                let secret = if self.secret_exists && self.use_existing_secret {
                    "Using existing API key secret".to_string()
                } else {
                    format!("Setting up {} secret", self.secret_name)
                };
                let steps: Vec<String> = if self.skip_workflow == Some(true) {
                    vec!["Getting repository information".into(), secret]
                } else {
                    let files = if self.selected_workflows.len() > 1 { "Creating workflow files" } else { "Creating workflow file" };
                    vec!["Getting repository information".into(), "Creating branch".into(), files.into(), secret, "Opening pull request page".into()]
                };
                for (index, label) in steps.iter().enumerate() {
                    group.progress(label, index.cmp(&self.install_step), theme);
                }
            }
            Step::Success if self.app_only => {
                group.status(Status::Success, "GitHub App installed", Some("Run /install-github-app again to set up GitHub Actions workflows."), theme);
            }
            Step::Success => {
                let skip = self.skip_workflow == Some(true);
                group.status(Status::Success, if skip { "Workflow file kept unchanged" } else { "GitHub Actions workflow created" }, None, theme);
                let secret = if self.secret_exists && self.use_existing_secret {
                    "Using existing ANTHROPIC_API_KEY secret".to_string()
                } else {
                    format!("{} saved as {} secret", if self.oauth_token { "Token" } else { "API key" }, self.secret_name)
                };
                group.status(Status::Success, &secret, None, theme);
                group.gap();
                group.push(Line::from(Span::styled("Next steps", Style::default().add_modifier(Modifier::BOLD))));
                group.bullet("Install the Claude GitHub App if you haven't already", Style::default(), 0);
                if !skip {
                    group.bullet("Create the pull request from the page in your browser, then merge it", Style::default(), 0);
                }
            }
            Step::Error => {
                let error = self.error.clone().unwrap_or_default();
                let headline = self.error_reason.clone().unwrap_or_else(|| error.clone());
                let detail = self.error_reason.as_ref().map(|_| error.as_str()).filter(|detail| !detail.is_empty());
                group.status(Status::Error, &headline, detail, theme);
                if !self.error_instructions.is_empty() {
                    group.gap();
                    for line in &self.error_instructions {
                        group.text(line, Style::default());
                    }
                }
                group.gap();
                group.learn_more(github::SETUP_DOCS, theme);
            }
            Step::SelectWorkflows => {
                group.text("We'll create a workflow file in your repository for each one you select.", Style::default());
                group.gap();
                let accent = Style::default().fg(theme.suggestion);
                for (index, (name, label, description)) in WORKFLOWS.iter().enumerate() {
                    let focused = index == self.focus;
                    let checked = self.selected_workflows.iter().any(|picked| picked == name);
                    let mark = Style::default().fg(if checked { theme.success } else { theme.text });
                    group.push(Line::from(vec![
                        if focused { Span::styled("\u{276f}", accent) } else { Span::raw(" ") },
                        Span::raw(" "),
                        Span::styled(format!("[{}]", if checked { "\u{2714}" } else { " " }), mark),
                        Span::raw(" "),
                        Span::styled(label.to_string(), if focused { accent } else { Style::default() }),
                    ]));
                    group.push(Line::from(vec![Span::raw("      "), Span::styled(description.to_string(), dim)]));
                }
                if self.missing {
                    group.gap();
                    group.status(Status::Error, "Select at least one workflow to continue", None, theme);
                }
                group.gap();
                group.learn_more(github::EXAMPLES_URL, theme);
                inside.push(Declaration::inside(vec![
                    Hint { on: vec!["up".into(), "down".into()], hint: Some("navigate".into()), ..Hint::default() },
                    Hint::on("space", "toggle"),
                    Hint::on("enter", "confirm"),
                ]));
            }
            Step::OauthFlow => {}
        }
        inside
    }

    pub(crate) fn lines(&self, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        if let (Step::OauthFlow, Some(screen)) = (self.step, self.token.as_ref()) {
            return screen.lines(width, theme);
        }
        let color: Option<Color> = matches!(self.step, Step::ConfirmSetup | Step::SetupActionsPrompt).then_some(theme.suggestion);
        let colored = color.map_or_else(Style::default, |color| Style::default().fg(color));
        let mut out = vec![
            Line::from(Span::styled("\u{2500}".repeat(width), colored)),
            Line::from(vec![Span::raw("  "), Span::styled(TITLE, colored.add_modifier(Modifier::BOLD))]),
        ];
        if let Some(subtitle) = self.subtitle() {
            out.push(Line::from(vec![Span::raw("  "), Span::styled(subtitle, theme.dim_style())]));
        }
        out.push(Line::default());
        let inner = width.saturating_sub(4).max(1);
        let mut group = Group::new(inner, "  ");
        let inside = self.body(&mut group, theme);
        while group.rows.last().is_some_and(|line| line.width() == 0) {
            group.rows.pop();
        }
        out.extend(group.rows);
        out.push(Line::default());
        let finished = matches!(self.step, Step::Success | Step::Error);
        let stopping = self.step == Step::Creating && self.stop_requested;
        let hint = if stopping {
            "Stopping after the step in progress\u{2026}".to_string()
        } else {
            let enter = if finished || self.step == Step::Creating {
                ""
            } else if self.step == Step::ConfirmSetup {
                "confirm"
            } else {
                "continue"
            };
            let escape = if finished {
                "close"
            } else if self.step == Step::SelectWorkflows || self.go_back_to_options() {
                "go back"
            } else {
                "cancel"
            };
            let enter_runs = matches!(self.step, Step::Warnings | Step::InstallApp | Step::Success | Step::Error);
            let keys = if enter_runs { vec![Hint::action("confirm:yes", "Confirmation", Some(""))] } else { Vec::new() };
            hints::dialog_row(&inside, keys, Some(enter), Some(escape), Some(inner))
        };
        out.push(Line::from(vec![Span::raw("  "), Span::styled(hint, theme.dim_style())]));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::github::tests::Fake;
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn typed(wizard: &mut Wizard, text: &str) {
        for c in text.chars() {
            wizard.key(key(KeyCode::Char(c)));
        }
    }

    fn settle(wizard: &mut Wizard) -> Outcome {
        for _ in 0..200 {
            if let Outcome::Done(text) = wizard.service() {
                return Outcome::Done(text);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Outcome::Stay
    }

    fn text(wizard: &Wizard) -> String {
        let theme = Theme::default();
        let rows: Vec<String> = wizard.lines(100, &theme).iter().map(|line| line.spans.iter().map(|span| span.content.to_string()).collect()).collect();
        rows.join("\n").split_whitespace().collect::<Vec<_>>().join(" ")
    }

    fn attended() -> bool {
        false
    }

    #[test]
    fn an_unattended_background_session_refuses_before_any_check() {
        let runner = Arc::new(Fake::default());
        let Opened::System(text) = open_with(runner.clone(), Path::new("/nonexistent"), None, true) else { panic!() };
        assert_eq!(text, "Can't run /install-github-app while no terminal is attached to this background session. Attach to it and run the command again.");
        assert!(runner.calls().is_empty());
    }

    #[test]
    fn the_api_key_path_sets_up_both_workflows_and_the_secret() {
        let runner = Arc::new(
            Fake::default()
                .answer("sh gh auth status -a", 0, "  - Token scopes: 'repo', 'workflow'\n", "")
                .answer("gh api repos/o/r --jq .permissions.admin", 0, "true\n", "")
                .answer("gh api repos/o/r/contents/.github/workflows/claude.yml --jq .sha", 1, "", "HTTP 404")
                .answer("gh api repos/o/r/contents/.github/workflows/claude-code-review.yml --jq .sha", 1, "", "HTTP 404")
                .answer("gh api repos/o/r --jq .default_branch", 0, "main\n", "")
                .answer("gh secret list", 0, "OTHER\t2024\n", ""),
        );
        let mut wizard = Wizard::new(runner.clone(), Path::new("/nonexistent"), None, false, attended);
        assert!(text(&wizard).contains("Checking GitHub CLI installation\u{2026}"));
        settle(&mut wizard);
        assert_eq!(wizard.step, Step::ChooseRepo);
        wizard.key(key(KeyCode::Enter));
        assert!(text(&wizard).contains("Enter a repository name to continue"));
        typed(&mut wizard, "o/r");
        wizard.key(key(KeyCode::Enter));
        settle(&mut wizard);
        assert_eq!(wizard.step, Step::InstallApp);
        assert!(text(&wizard).contains("grant it access to o/r. Continue here once the app is installed."));
        wizard.key(key(KeyCode::Enter));
        assert_eq!(wizard.step, Step::SetupActionsPrompt);
        wizard.key(key(KeyCode::Enter));
        assert_eq!(wizard.step, Step::SelectWorkflows);
        wizard.key(key(KeyCode::Enter));
        assert_eq!(wizard.step, Step::ApiKey);
        assert!(text(&wizard).contains("Create a key at https://platform.claude.com/settings/keys"));
        typed(&mut wizard, "sk-ant-1");
        assert!(text(&wizard).contains("> ********"));
        wizard.key(key(KeyCode::Enter));
        settle(&mut wizard);
        assert_eq!(wizard.step, Step::ConfirmSetup);
        let screen = text(&wizard);
        assert!(screen.contains("Make these changes to o/r?"));
        assert!(screen.contains("\u{25cf} Push a branch with the @Claude Code and Claude Code Review workflows"));
        assert!(screen.contains("\u{25cf} Save your API key as the secret ANTHROPIC_API_KEY, replacing any secret of that name"));
        assert!(screen.contains("\u{276f} No, cancel"));
        wizard.key(key(KeyCode::Down));
        wizard.key(key(KeyCode::Enter));
        settle(&mut wizard);
        assert_eq!(wizard.step, Step::Success);
        let screen = text(&wizard);
        assert!(screen.contains("\u{2714} GitHub Actions workflow created"));
        assert!(screen.contains("\u{2714} API key saved as ANTHROPIC_API_KEY secret"));
        assert!(runner.calls().contains(&"gh secret set ANTHROPIC_API_KEY --body sk-ant-1 --repo o/r".to_string()));
        assert!(runner.calls().iter().any(|call| call == "open https://github.com/apps/claude"));
        assert_eq!(wizard.key(key(KeyCode::Enter)), Outcome::Done("GitHub Actions set up".into()));
    }

    #[test]
    fn an_existing_secret_can_be_kept_and_esc_cancels() {
        let runner = Arc::new(
            Fake::default()
                .answer("sh gh auth status -a", 0, "", "")
                .answer("gh api repos/o/r --jq .permissions.admin", 0, "true", "")
                .answer("gh api repos/o/r/contents/.github/workflows/claude.yml --jq .sha", 0, "abc", "")
                .answer("gh secret list", 0, "ANTHROPIC_API_KEY\t2024-01-01\n", ""),
        );
        let mut wizard = Wizard::new(runner, Path::new("/nonexistent"), Some("sk-existing".into()), false, attended);
        settle(&mut wizard);
        typed(&mut wizard, "o/r");
        wizard.key(key(KeyCode::Enter));
        settle(&mut wizard);
        wizard.key(key(KeyCode::Enter));
        wizard.key(key(KeyCode::Enter));
        assert_eq!(wizard.step, Step::CheckExistingWorkflow);
        assert!(text(&wizard).contains("o/r already has a Claude workflow at .github/workflows/claude.yml."));
        wizard.key(key(KeyCode::Char('2')));
        settle(&mut wizard);
        assert_eq!(wizard.step, Step::CheckExistingSecret);
        assert!(text(&wizard).contains("\u{26a0} ANTHROPIC_API_KEY already exists in repository secrets"));
        wizard.key(key(KeyCode::Down));
        typed(&mut wizard, "MY-KEY");
        assert_eq!(wizard.typed_secret.string(), "MYKEY");
        assert_eq!(wizard.key(key(KeyCode::Esc)), Outcome::Done("Installation cancelled".into()));
    }
}
