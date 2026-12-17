use std::io::IsTerminal;
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::onboarding::{self, ExitPresses, InlineFrame, OnboardingTerminal};
use crate::tui::login_dialog::{
    code_field, copy_url, sign_in_link, spinner_glyph, CodeField, Copied, COPIED_FOR, NO_LISTENER,
    PASTE_LABEL, PASTE_LABEL_NO_LISTENER, SIGN_IN_LEAD, SIGN_IN_LEAD_NO_LISTENER,
};
use crate::tui::markdown::Theme;

const EXPIRES_IN: i64 = 31_536_000;
const REVEAL_AFTER: Duration = Duration::from_secs(3);
const SCOPE: &str = "user:inference";
const POLICY_REFUSAL: &str = "setup-token creates a long-lived Claude.ai subscription token, which this policy does not permit.";

enum Screen<'a> {
    Opening,
    Finishing,
    Waiting { url: &'a str, input: &'a Input, no_listener: bool },
    Error(&'a str),
    Retrying,
    Success { token: &'a str, seconds: i64 },
}

fn validity(seconds: i64) -> String {
    let days = (seconds as f64 / 86_400.0).round() as i64;
    match days {
        days if days < 1 => "less than a day".into(),
        365 => "1 year".into(),
        1 => "1 day".into(),
        days => format!("{days} days"),
    }
}

#[derive(Default)]
struct Input {
    field: CodeField,
    copied: Option<(Copied, Instant)>,
    problem: Option<&'static str>,
}

fn screen(rows: &mut Vec<Line<'static>>, state: &Screen, width: usize, theme: &Theme) {
    let start = rows.len();
    let bold = Style::default().add_modifier(Modifier::BOLD);
    rows.push(Line::from(Span::styled(
        " This will guide you through long-lived (1-year) auth token setup for your Claude account. Claude subscription required.",
        bold,
    )));
    rows.push(Line::default());
    match state {
        Screen::Opening | Screen::Finishing => {
            let label = if matches!(state, Screen::Opening) { " Opening browser to sign in…" } else { " Finishing sign-in…" };
            rows.push(Line::from(vec![
                Span::raw(" "), Span::styled(spinner_glyph(), Style::default().fg(theme.text)), Span::raw(label),
            ]));
        }
        Screen::Waiting { url, input, no_listener } => {
            if *no_listener {
                rows.push(Line::from(format!(" {NO_LISTENER}")));
                rows.push(Line::default());
            }
            let lead = if *no_listener { SIGN_IN_LEAD_NO_LISTENER } else { SIGN_IN_LEAD };
            let problem = input.problem.filter(|_| !input.field.has_code());
            sign_in_link(rows, " ", lead, url, input.copied, width, theme, problem.is_none());
            rows.push(Line::default());
            let label = if *no_listener { PASTE_LABEL_NO_LISTENER } else { PASTE_LABEL };
            code_field(rows, " ", label, &input.field, true, problem, width, theme);
        }
        Screen::Error(message) => {
            rows.push(Line::from(Span::styled(format!(" OAuth error: {message}"), Style::default().fg(theme.error))));
            rows.push(Line::default());
            rows.push(Line::default());
            rows.push(Line::from(" Press Enter to retry."));
        }
        Screen::Retrying => rows.push(Line::from(" Retrying…")),
        Screen::Success { token, seconds } => {
            rows.push(Line::default());
            rows.push(Line::from(Span::styled(" ✔ Long-lived authentication token created", Style::default().fg(theme.success))));
            rows.push(Line::default());
            rows.push(Line::from(format!(" Your OAuth token (valid for {}):", validity(*seconds))));
            rows.push(Line::default());
            rows.push(Line::from(Span::styled(format!(" {token}"), Style::default().fg(theme.warning))));
            let dim = theme.dim_style();
            rows.push(Line::default());
            rows.push(Line::from(Span::styled(" Store this token securely. You won't be able to see it again.", dim)));
            rows.push(Line::default());
            rows.push(Line::from(Span::styled(" Use this token by setting: export CLAUDE_CODE_OAUTH_TOKEN=<token>", dim)));
            rows.push(Line::default());
            rows.push(Line::from(Span::styled(format!(" You can revoke it later at {}", crate::oauth::claude_code_settings_url()), dim)));
            rows.push(Line::default());
        }
    }
    onboarding::wrap_styled_rows(rows, start, width, 1);
}

struct Painter {
    terminal: OnboardingTerminal,
    frame: InlineFrame,
    area: Rect,
    header: Vec<Line<'static>>,
    theme_name: String,
    theme: Theme,
    warn: bool,
    exit: ExitPresses,
}

impl Painter {
    fn new() -> anyhow::Result<Self> {
        let theme_name = onboarding::gate_theme();
        Ok(Self {
            terminal: OnboardingTerminal::with_links(crate::daemon_client::force_hyperlink().unwrap_or(true))?,
            frame: InlineFrame::default(),
            area: Rect::default(),
            header: Vec::new(),
            theme: Theme::for_name(&theme_name),
            theme_name,
            warn: other_auth_configured(),
            exit: ExitPresses::default(),
        })
    }

    fn paint(&mut self, state: &Screen) -> anyhow::Result<()> {
        let terminal = self.terminal.terminal();
        let size = terminal.size()?;
        let area = Rect::new(0, 0, size.width, size.height);
        let width = usize::from(area.width).max(1);
        if area != self.area {
            self.area = area;
            self.header = onboarding::welcome_rows(&self.theme_name, area);
            self.header.push(Line::default());
            if self.warn {
                let start = self.header.len();
                let warning = Style::default().fg(self.theme.warning);
                self.header.push(Line::from(Span::styled(
                    "⚠ You already have authentication configured via environment variable or API key helper.",
                    warning,
                )));
                self.header.push(Line::from(Span::styled(
                    "The setup-token command will create a new OAuth token which you can use instead.",
                    warning,
                )));
                self.header.push(Line::default());
                onboarding::wrap_styled_rows(&mut self.header, start, width, 0);
            }
        }
        let mut rows = self.header.clone();
        screen(&mut rows, state, width, &self.theme);
        if let Some(key) = self.exit.notice {
            let chord = if key == "Ctrl-C" { "ctrl+c" } else { "ctrl+d" };
            rows.push(Line::default());
            rows.push(Line::from(Span::styled(format!(" {chord} again to exit"), self.theme.dim_style())));
        }
        self.frame.draw(terminal, area, rows)
    }

    fn interrupt(exit: &mut ExitPresses, event: &Event) -> Option<bool> {
        let Event::Key(key) = event else { return None };
        if !key.modifiers.contains(KeyModifiers::CONTROL) {
            return None;
        }
        let index = match key.code {
            KeyCode::Char('c') => 0,
            KeyCode::Char('d') => 1,
            _ => return None,
        };
        Some(exit.press(index, Instant::now()))
    }
}

impl Drop for Painter {
    fn drop(&mut self) {
        let terminal = self.terminal.terminal();
        let _ = self.frame.park_below(terminal, self.area.height);
        let _ = ratatui::backend::Backend::flush(terminal.backend_mut());
        crate::ansi::set_frame_rows(0);
    }
}

fn read_keys(tx: tokio::sync::mpsc::UnboundedSender<Event>) -> std::io::Result<()> {
    while !tx.is_closed() {
        if !event::poll(Duration::from_millis(250))? {
            continue;
        }
        let event = event::read()?;
        if !matches!(&event, Event::Key(key) if key.kind == KeyEventKind::Release) && tx.send(event).is_err() {
            break;
        }
    }
    Ok(())
}

fn other_auth_configured() -> bool {
    let set = |name: &str| crate::runtime_env::var(name).is_ok_and(|value| !value.trim().is_empty());
    let cwd = std::env::current_dir().unwrap_or_default();
    crate::config::env_key_approved()
        || set("ANTHROPIC_AUTH_TOKEN")
        || set("CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR")
        || !crate::mcp_login::first_party_provider()
        || crate::config::load_settings(&cwd, None, None, false).merged.api_key_helper.is_some()
}

fn login_method_refusal() -> Option<String> {
    let cwd = std::env::current_dir().unwrap_or_default();
    let _ = crate::config::load_settings(&cwd, None, None, false);
    crate::sdk_control::queries::force_login_method_refusal(true)
}

fn form(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => out.push(byte as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

pub(crate) fn random_b64() -> String {
    let mut bytes = Vec::with_capacity(32);
    bytes.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    bytes.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

pub(crate) fn authorize_url(endpoints: &crate::oauth::Endpoints, redirect: &str, challenge: &str, state: &str) -> String {
    format!(
        "{}?code=true&client_id={}&response_type=code&redirect_uri={}&scope={}&code_challenge={challenge}&code_challenge_method=S256&state={state}",
        endpoints.claude_ai_authorize_url,
        form(&endpoints.client_id),
        form(redirect),
        form(SCOPE)
    )
}

pub(crate) fn open_browser(url: &str) {
    crate::platform::opener::spawn_url(url);
}

pub(crate) async fn exchange(endpoints: &crate::oauth::Endpoints, code: &str, verifier: &str, state: &str, redirect: &str, pasted: bool) -> Result<(String, i64), String> {
    exchange_tokens(endpoints, code, verifier, state, redirect, pasted).await.map_err(|error| error.to_string())
}

async fn exchange_tokens(endpoints: &crate::oauth::Endpoints, code: &str, verifier: &str, state: &str, redirect: &str, pasted: bool) -> anyhow::Result<(String, i64)> {
    let value = crate::design_login::exchange_code(endpoints, code, verifier, state, redirect, Some(EXPIRES_IN), pasted).await?;
    let token = value.get("access_token").and_then(Value::as_str).ok_or_else(|| anyhow::anyhow!("Token response did not include an access token"))?.to_string();
    let expires_in = value.get("expires_in").and_then(Value::as_i64).unwrap_or(0);
    Ok((token, chrono::Utc::now().timestamp_millis() + expires_in * 1000))
}

pub(crate) enum Incoming {
    Code(String, Option<tokio::net::TcpStream>),
    Failed(String),
    Denied { error: String, description: Option<String>, uri: Option<String> },
}

pub(crate) const ACCOUNT_ON_HOLD: &str = "account_on_hold";

pub(crate) fn denial_message(error: &str, description: Option<&str>) -> String {
    match description {
        Some(description) => format!("{error}: {description}"),
        None => error.to_string(),
    }
}

fn query_value(target: &str, key: &str) -> Option<String> {
    let url = reqwest::Url::parse(&format!("http://localhost{target}")).ok()?;
    url.query_pairs().find(|(name, _)| name == key).map(|(_, value)| value.into_owned())
}

pub(crate) async fn respond(socket: &mut tokio::net::TcpStream, status: &str, headers: &str, body: &str) {
    let response = format!("HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    let _ = socket.write_all(response.as_bytes()).await;
    let _ = socket.shutdown().await;
}

pub(crate) async fn serve_callback(listener: tokio::net::TcpListener, state: String, deliver: tokio::sync::mpsc::UnboundedSender<Incoming>) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else { return };
        let mut head = vec![0u8; 16 * 1024];
        let Ok(Ok(read)) = tokio::time::timeout(Duration::from_secs(10), socket.read(&mut head)).await else { continue };
        let text = String::from_utf8_lossy(&head[..read]).into_owned();
        let target = text.lines().next().and_then(|line| line.split_whitespace().nth(1)).unwrap_or("/").to_string();
        if target.split('?').next() != Some("/callback") {
            respond(&mut socket, "404 Not Found", "", "").await;
            continue;
        }
        let code = query_value(&target, "code").filter(|code| !code.is_empty());
        let error = query_value(&target, "error").filter(|error| !error.is_empty());
        let answer_errors = || crate::config::growthbook_feature("tengu_lively_beaver") == Some(Value::Bool(true));
        if let (None, Some(error)) = (&code, error) {
            if answer_errors() {
                if query_value(&target, "state").as_deref() != Some(state.as_str()) {
                    respond(&mut socket, "400 Bad Request", "", "Invalid state parameter").await;
                    let _ = deliver.send(Incoming::Failed("Invalid state parameter".into()));
                    continue;
                }
                let description = query_value(&target, "error_description");
                let on_hold = description.as_deref() == Some(ACCOUNT_ON_HOLD);
                let body = if on_hold {
                    "Your account is on hold. You can close this window."
                } else {
                    "Sign-in was canceled or failed. You can close this window."
                };
                respond(&mut socket, "200 OK", "Content-Type: text/plain; charset=utf-8\r\n", body).await;
                let uri = on_hold.then(|| crate::oauth::on_hold_url(query_value(&target, "error_uri").as_deref()));
                let _ = deliver.send(Incoming::Denied { error, description, uri });
                return;
            }
        }
        let Some(code) = code else {
            respond(&mut socket, "400 Bad Request", "", "Authorization code not found").await;
            let _ = deliver.send(Incoming::Failed("No authorization code received".into()));
            continue;
        };
        if query_value(&target, "state").as_deref() != Some(state.as_str()) {
            respond(&mut socket, "400 Bad Request", "", "Invalid state parameter").await;
            let _ = deliver.send(Incoming::Failed("Invalid state parameter".into()));
            continue;
        }
        let _ = deliver.send(Incoming::Code(code, Some(socket)));
        return;
    }
}

enum Attempt {
    Token(String, i64),
    Failed(String),
    Interrupted,
}

async fn attempt(painter: &mut Painter, keys: &mut UnboundedReceiver<Event>) -> anyhow::Result<Attempt> {
    let endpoints = match crate::oauth::endpoints() {
        Ok(endpoints) => endpoints,
        Err(error) => return Ok(Attempt::Failed(error.to_string())),
    };
    let verifier = random_b64();
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let state = random_b64();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.ok();
    let no_listener = listener.is_none();
    let port = listener.as_ref().and_then(|listener| listener.local_addr().ok()).map_or(0, |address| address.port());
    let manual = authorize_url(&endpoints, &endpoints.manual_redirect_url, &challenge, &state);
    let shown = crate::oauth::sign_in_link(&manual);
    let (deliver, mut incoming) = tokio::sync::mpsc::unbounded_channel();
    let mut input = Input::default();
    let started = Instant::now();
    let callback = async {
        if let Some(listener) = listener {
            let url = authorize_url(&endpoints, &format!("http://localhost:{port}/callback"), &challenge, &state);
            open_browser(&url);
            serve_callback(listener, state.clone(), deliver).await;
        }
        std::future::pending::<()>().await
    };
    tokio::pin!(callback);
    let (code, pending) = loop {
        let reveal = no_listener || started.elapsed() >= REVEAL_AFTER;
        if reveal {
            painter.paint(&Screen::Waiting { url: &shown, input: &input, no_listener })?;
        } else {
            painter.paint(&Screen::Opening)?;
        }
        let timed = !reveal || painter.exit.notice.is_some() || matches!(input.copied, Some((Copied::Native, _)));
        let event = tokio::select! {
            _ = &mut callback => unreachable!(),
            _ = tokio::time::sleep(Duration::from_millis(80)), if timed => {
                painter.exit.expire(Instant::now());
                if input.copied.is_some_and(|(via, at)| via == Copied::Native && at.elapsed() >= COPIED_FOR) {
                    input.copied = None;
                }
                continue;
            }
            arrived = incoming.recv(), if !no_listener => match arrived {
                Some(Incoming::Code(code, socket)) => break (code, socket),
                Some(Incoming::Failed(message)) => return Ok(Attempt::Failed(message)),
                Some(Incoming::Denied { error, description, .. }) => return Ok(Attempt::Failed(denial_message(&error, description.as_deref()))),
                None => return Ok(Attempt::Interrupted),
            },
            pressed = keys.recv() => match pressed {
                Some(event) => event,
                None => return Ok(Attempt::Interrupted),
            },
        };
        if let Some(exit) = Painter::interrupt(&mut painter.exit, &event) {
            if exit {
                painter.exit.notice = None;
                if reveal {
                    painter.paint(&Screen::Waiting { url: &shown, input: &input, no_listener })?;
                } else {
                    painter.paint(&Screen::Opening)?;
                }
                return Ok(Attempt::Interrupted);
            }
            if matches!(event, Event::Key(key) if key.code == KeyCode::Char('c')) {
                input.field.clear();
            }
            continue;
        }
        match event {
            Event::Paste(text) => input.field.insert(&text),
            Event::Key(key) if key.code == KeyCode::Enter => {
                let pasted = input.field.text();
                input.field.clear();
                if pasted.trim().is_empty() {
                    continue;
                }
                match crate::oauth::parse_pasted_code(&pasted) {
                    Ok((code, _)) => break (code, None),
                    Err(problem) => input.problem = Some(problem),
                }
            }
            Event::Key(key) => { input.field.key(&key); }
            _ => {}
        }
        if reveal && input.field.only_c() {
            input.field.clear();
            input.copied = Some((copy_url(&shown), Instant::now()));
        }
    };
    painter.paint(&Screen::Finishing)?;
    let redirect = if pending.is_some() { format!("http://localhost:{port}/callback") } else { endpoints.manual_redirect_url.clone() };
    let exchanged = exchange_tokens(&endpoints, &code, &verifier, &state, &redirect, pending.is_none())
        .await
        .map_err(|error| crate::oauth::sign_in_request_message(&error).unwrap_or_else(|| error.to_string()));
    if let Some(mut socket) = pending {
        let location = format!("Location: {}\r\n", endpoints.claude_ai_success_url);
        respond(&mut socket, "302 Found", &location, "").await;
    }
    Ok(match exchanged {
        Ok((token, expires_at)) => {
            let _ = crate::oauth::fetch_profile(&endpoints, &token).await;
            Attempt::Token(token, expires_at)
        }
        Err(message) => Attempt::Failed(message),
    })
}

async fn interactive() -> anyhow::Result<i32> {
    let mut painter = Painter::new()?;
    let (tx, mut keys) = tokio::sync::mpsc::unbounded_channel();
    let reader = tokio::task::spawn_blocking(move || read_keys(tx));
    let outcome = run_attempts(&mut painter, &mut keys).await;
    keys.close();
    let _ = event::wake();
    reader.await??;
    outcome
}

async fn run_attempts(painter: &mut Painter, keys: &mut UnboundedReceiver<Event>) -> anyhow::Result<i32> {
    loop {
        match attempt(painter, keys).await? {
            Attempt::Token(token, expires_at) => {
                let seconds = ((expires_at - chrono::Utc::now().timestamp_millis()) as f64 / 1000.0).round() as i64;
                painter.paint(&Screen::Success { token: &token, seconds })?;
                tokio::time::sleep(Duration::from_millis(500)).await;
                return Ok(0);
            }
            Attempt::Failed(message) => {
                loop {
                    painter.paint(&Screen::Error(&message))?;
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(80)), if painter.exit.notice.is_some() => painter.exit.expire(Instant::now()),
                        event = keys.recv() => {
                            let Some(event) = event else { return Ok(130) };
                            if Painter::interrupt(&mut painter.exit, &event) == Some(true) {
                                painter.exit.notice = None;
                                painter.paint(&Screen::Error(&message))?;
                                return Ok(130);
                            }
                            if matches!(event, Event::Key(key) if key.code == KeyCode::Enter) {
                                break;
                            }
                        }
                    }
                }
                painter.paint(&Screen::Retrying)?;
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            Attempt::Interrupted => return Ok(130),
        }
    }
}

pub async fn run() -> i32 {
    if let Some(refusal) = login_method_refusal() {
        eprint!("{refusal}\n{POLICY_REFUSAL}\n");
        return 1;
    }
    if !std::io::stdin().is_terminal() {
        std::future::pending::<()>().await;
    }
    crate::early_input::hand_over();
    if let Err(error) = crossterm::terminal::enable_raw_mode() {
        eprintln!("{error}");
        return 1;
    }
    let _ = crossterm::execute!(std::io::stdout(), event::EnableBracketedPaste, crossterm::style::Print("\x1b[?2031h"), event::EnableFocusChange);
    let outcome = interactive().await;
    crate::tui::write_exit_teardown(false, true, true);
    let _ = crossterm::terminal::disable_raw_mode();
    outcome.unwrap_or_else(|error| {
        eprintln!("{error}");
        1
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_token_requires_two_matching_interrupts() {
        let mut exit = ExitPresses::default();
        let ctrl = |c| Event::Key(event::KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
        assert_eq!(Painter::interrupt(&mut exit, &ctrl('c')), Some(false));
        assert_eq!(Painter::interrupt(&mut exit, &ctrl('d')), Some(false));
        assert_eq!(Painter::interrupt(&mut exit, &ctrl('d')), Some(true));
        assert_eq!(Painter::interrupt(&mut exit, &ctrl('c')), Some(true));
    }

    #[test]
    fn setup_token_shows_the_short_claude_ai_sign_in_link() {
        let endpoints = crate::oauth::endpoints().unwrap();
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(b"verifier"));
        let manual = authorize_url(&endpoints, &endpoints.manual_redirect_url, &challenge, "state");
        assert_eq!(crate::oauth::sign_in_link(&manual), format!("https://claude.ai/oauth/authorize?I{challenge}"));
    }

    #[test]
    fn the_setup_token_sign_in_rows_carry_the_copy_state() {
        let url = "https://claude.ai/oauth/authorize?Iabc";
        let waiting = |typed: &str, copied: Option<Copied>, no_listener: bool| -> Vec<String> {
            let mut input = Input { copied: copied.map(|via| (via, Instant::now())), ..Input::default() };
            input.field.insert(typed);
            let mut rows = Vec::new();
            screen(&mut rows, &Screen::Waiting { url, input: &input, no_listener }, 120, &Theme::for_name("dark"));
            rows.iter().skip(2).map(|line| line.to_string().trim_end().to_owned()).collect()
        };
        let lead = " Browser didn't open? Use the URL below to sign in";
        let rows = waiting("", None, false);
        assert_eq!(rows[..3], [format!("{lead} (c to copy)"), String::new(), url.to_string()]);
        assert_eq!(rows[rows.len() - 2..], [" Paste code here if prompted", " >"]);
        assert_eq!(waiting("", Some(Copied::Native), false)[0], format!("{lead} (Copied!)"));
        assert_eq!(waiting("", Some(Copied::Osc52), false)[..3], [lead.to_string(), " (Sent via OSC 52 \u{b7} select the URL manually if paste fails)".to_string(), String::new()]);
        assert_eq!(waiting("", Some(Copied::None), false)[1], " (Couldn't copy \u{b7} select the URL and copy it with your terminal)");
        let manual = waiting("ab", None, true);
        assert_eq!(manual[..3], [format!(" {NO_LISTENER}"), String::new(), " Use the URL below to sign in (c to copy)".to_string()]);
        assert_eq!(manual[manual.len() - 2..], [" Paste code here", " > **"]);
    }

    #[test]
    fn narrow_setup_preserves_the_whole_link_and_masks_bracketed_paste() {
        let url = format!("https://claude.ai/oauth/authorize?I{}", "a".repeat(43));
        let mut input = Input::default();
        input.field.insert("fixture\r\nvalue");
        let mut rows = Vec::new();
        screen(&mut rows, &Screen::Waiting { url: &url, input: &input, no_listener: false }, 44, &Theme::for_name("dark"));
        let text: Vec<_> = rows.iter().map(Line::to_string).collect();
        let at = text.iter().position(|line| line.starts_with("https:")).unwrap();
        assert_eq!(text[at..at + 2].concat(), url);
        assert!(text.iter().all(|line| !line.contains("fixture")));
        assert_eq!(text.last().unwrap().trim_end(), " > ************");
    }

    #[test]
    fn narrow_success_keeps_the_entire_token_and_expiry() {
        let token = "fixture".repeat(16);
        let mut rows = Vec::new();
        screen(&mut rows, &Screen::Success { token: &token, seconds: EXPIRES_IN }, 44, &Theme::for_name("dark"));
        let text = rows.iter().map(|row| row.to_string().trim().to_owned()).collect::<String>();
        assert!(text.contains("valid for 1 year"));
        assert!(text.contains(&token));
    }
}
