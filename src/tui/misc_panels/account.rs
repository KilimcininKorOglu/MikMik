use std::future::Future;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;
use tokio::sync::oneshot;
use bun_width::StringWidth;

use super::{guide, head, wrap, wrapped, MiscPanel};
use crate::tui::dialog_guide::Escape;
use crate::account_commands as account;
use crate::tui::markdown::{ansi_color, color, Theme};
use crate::tui::{login_dialog, memory_panel, App, UiItem};
use crate::usage_credits::{self, Check};

const UPGRADE_LOGIN: &str = "Starting new login following /upgrade. Exit with Ctrl-C to use existing account.";
const USAGE_CREDITS_LOGIN: &str =
    "Starting new login following /usage-credits. Exit with Ctrl-C to use existing account.";
const PRIVACY_DISMISSED: &str = "Privacy settings dialog dismissed";
const PASSES_DISMISSED: &str = "Guest passes dialog dismissed";
const NO_REQUEST: &str = "No request sent to your admin.";
const LINK_COPIED: &str = "Referral link copied to clipboard!";
const PRIVACY_URL: &str = "https://claude.ai/settings/data-privacy-controls";
const LEARN_MORE: &str = "Learn more (https://www.anthropic.com/news/updates-to-our-consumer-terms) or read the updated Consumer Terms (https://anthropic.com/legal/terms) and Privacy Policy (https://anthropic.com/legal/privacy)";
const NEW_TERMS: [&str; 11] = [
    " _____________",
    " |          \\  \\",
    " | NEW TERMS \\__\\",
    " |              |",
    " |  ----------  |",
    " |  ----------  |",
    " |  ----------  |",
    " |  ----------  |",
    " |  ----------  |",
    " |              |",
    " |______________|",
];

enum Finish {
    Result(String),
    System(String),
    Login(&'static str),
    Skip,
}

enum Step {
    Finish(Finish),
    Open(View),
}

enum View {
    Privacy(Privacy),
    Terms(Terms),
    Refused { problem: String, close: String },
    Passes(Passes),
    Admin(Admin),
    Purchase(super::purchase::Flow),
}

pub(in crate::tui) struct Dialog {
    command: &'static str,
    renamed: bool,
    view: Option<View>,
    pending: Option<oneshot::Receiver<Step>>,
}

struct Privacy {
    enabled: bool,
    domain_excluded: bool,
    login: account::OpenedLogin,
    refused: Option<(String, String)>,
}

#[derive(Clone, Copy)]
enum TermsChoice {
    OptIn,
    OptOut,
    Defer,
}

struct Terms {
    grace: bool,
    options: Vec<(&'static str, TermsChoice)>,
    focus: usize,
    login: account::OpenedLogin,
}

struct PassStatus {
    available: bool,
}

enum PassesState {
    Loading(oneshot::Receiver<Option<Loaded>>),
    Unavailable,
    Available(Loaded),
}

struct Loaded {
    passes: Vec<PassStatus>,
    link: Option<String>,
    reward: Option<String>,
}

struct Passes {
    state: PassesState,
}

struct Admin {
    extra: Option<Value>,
    focus: usize,
    sending: bool,
}

fn working<F>(future: F) -> Option<oneshot::Receiver<Step>>
where
    F: Future<Output = Step> + Send + 'static,
{
    let (sender, receiver) = oneshot::channel();
    tokio::spawn(async move {
        let _ = sender.send(future.await);
    });
    Some(receiver)
}

pub(super) fn available(name: &str) -> bool {
    match name {
        "/upgrade" => account::upgrade_enabled(),
        "/privacy-settings" => account::privacy_enabled(),
        "/passes" => true,
        "/usage-credits" | "/extra-usage" => usage_credits::enabled(),
        _ => false,
    }
}

pub(super) fn open(app: &mut App, name: &str) {
    let (command, renamed, view, pending) = match name {
        "/upgrade" => ("upgrade", false, None, working(upgrade("upgrade_command"))),
        "/privacy-settings" => {
            if !account::grove_enabled_cached() {
                finish(app, "privacy-settings", false, Finish::Result(account::PRIVACY_REVIEW.into()));
                return;
            }
            ("privacy-settings", false, None, working(privacy_settings()))
        }
        "/passes" => {
            account::mark_passes_visited();
            ("passes", false, Some(View::Passes(Passes::load())), None)
        }
        "/usage-credits" => ("usage-credits", false, None, working(usage_credits_check(super::purchase::reduced_motion(&app.cwd)))),
        _ => ("extra-usage", true, None, working(usage_credits_check(super::purchase::reduced_motion(&app.cwd)))),
    };
    app.misc_panel = Some(MiscPanel::Account(Dialog { command, renamed, view, pending }));
}

pub(super) fn open_for_menu(app: &mut App, upgrade_plan: bool) {
    let pending = if upgrade_plan {
        working(upgrade("rate_limit_options_menu"))
    } else {
        working(usage_credits_check(super::purchase::reduced_motion(&app.cwd)))
    };
    app.misc_panel = Some(MiscPanel::Account(Dialog { command: "rate-limit-options", renamed: false, view: None, pending }));
    app.repin();
}

pub(super) fn open_for_trial(app: &mut App, upgrade_plan: bool) {
    let pending = if upgrade_plan {
        working(upgrade(crate::tui::pro_trial::CAMPAIGN))
    } else {
        working(usage_credits_check(super::purchase::reduced_motion(&app.cwd)))
    };
    app.misc_panel = Some(MiscPanel::Account(Dialog { command: crate::tui::pro_trial::COMMAND, renamed: false, view: None, pending }));
    app.repin();
}

async fn upgrade(campaign: &'static str) -> Step {
    if account::on_top_max_plan().await {
        return Step::Finish(Finish::Result(account::top_plan_text().to_string()));
    }
    usage_credits::open_browser(&account::upgrade_url(campaign)).await;
    Step::Finish(Finish::Login(UPGRADE_LOGIN))
}

async fn privacy_settings() -> Step {
    let Some(login) = account::OpenedLogin::read() else {
        return Step::Finish(Finish::Result(account::PRIVACY_REVIEW.into()));
    };
    let (settings, config) = tokio::join!(account::account_settings(), account::grove_config());
    let (Some(settings), Some(config)) = (settings, config) else {
        return Step::Finish(Finish::Result(account::PRIVACY_UNAVAILABLE.into()));
    };
    let domain_excluded = config.get("domain_excluded").and_then(Value::as_bool).unwrap_or(false);
    if let Some(enabled) = settings.get("grove_enabled").and_then(Value::as_bool) {
        return Step::Open(View::Privacy(Privacy { enabled, domain_excluded, login, refused: None }));
    }
    tokio::spawn(account::mark_grove_notice_viewed());
    let grace = config.get("notice_is_grace_period").and_then(Value::as_bool).unwrap_or(true);
    Step::Open(View::Terms(Terms::new(grace, domain_excluded, login)))
}

async fn privacy_result() -> Step {
    match account::account_settings().await {
        Some(settings) => {
            let shown = if settings.get("grove_enabled") == Some(&Value::Bool(true)) { "true" } else { "false" };
            Step::Finish(Finish::Result(format!("\"Help improve our AI models\" set to {shown}.")))
        }
        None => Step::Finish(Finish::System(account::PRIVACY_UNAVAILABLE.into())),
    }
}

async fn privacy_close(login: account::OpenedLogin) -> Step {
    match login.check() {
        account::LoginCheck::Same => privacy_result().await,
        check => Step::Finish(Finish::System(account::close_refusal(check))),
    }
}

async fn confirmed_save(login: &account::OpenedLogin, enabled: bool) -> Result<(), (String, String)> {
    match login.check() {
        account::LoginCheck::Same => {
            account::set_grove_enabled(enabled).await;
            Ok(())
        }
        check => Err(account::save_refusal(check)),
    }
}

async fn usage_credits_check(reduced_motion: bool) -> Step {
    if super::purchase::enabled() {
        return Step::Open(View::Purchase(super::purchase::Flow::start(reduced_motion)));
    }
    let finish = |text: String| Step::Finish(Finish::Result(text));
    match usage_credits::check(true, false).await {
        Check::Message(text) => finish(text),
        Check::ConfirmAdminRequest(_) if crate::bg_rv::background_session() => {
            finish(usage_credits::INTERACTIVE_ONLY.to_string())
        }
        Check::ConfirmAdminRequest(extra) => Step::Open(View::Admin(Admin { extra, focus: 1, sending: false })),
        Check::Browser { url, opened } if usage_credits::organization_plan() => finish(if opened {
            format!("Opened {url} in your browser to manage usage credits for your organization.")
        } else {
            format!("Visit {url} to manage usage credits for your organization.")
        }),
        Check::Browser { url, opened: false } => finish(format!("Visit {url} to manage usage credits.")),
        Check::Browser { opened: true, .. } => Step::Finish(Finish::Login(USAGE_CREDITS_LOGIN)),
    }
}

impl Terms {
    fn new(grace: bool, domain_excluded: bool, login: account::OpenedLogin) -> Terms {
        let mut options = if domain_excluded {
            vec![("Accept terms \u{b7} Help improve our AI models: OFF (for emails with your domain)", TermsChoice::OptOut)]
        } else {
            vec![
                ("Accept terms \u{b7} Help improve our AI models: ON", TermsChoice::OptIn),
                ("Accept terms \u{b7} Help improve our AI models: OFF", TermsChoice::OptOut),
            ]
        };
        if grace {
            options.push(("Not now", TermsChoice::Defer));
        }
        Terms { grace, options, focus: 0, login }
    }
}

impl Passes {
    fn load() -> Passes {
        let (sender, receiver) = oneshot::channel();
        tokio::spawn(async move {
            let _ = sender.send(load_passes().await);
        });
        Passes { state: PassesState::Loading(receiver) }
    }
}

async fn load_passes() -> Option<Loaded> {
    let eligibility = account::passes_eligibility().filter(|eligibility| eligibility.eligible)?;
    let redemptions = account::referral_redemptions(&eligibility.campaign).await.ok()?;
    let used = redemptions.get("redemptions").and_then(Value::as_array).cloned().unwrap_or_default();
    let limit = redemptions
        .get("limit")
        .and_then(Value::as_u64)
        .filter(|limit| *limit > 0)
        .unwrap_or(3) as usize;
    let passes = (0..limit)
        .map(|index| PassStatus {
            available: used.get(index).is_none_or(|entry| matches!(entry, Value::Null | Value::Bool(false))),
        })
        .collect();
    Some(Loaded { passes, link: eligibility.referral_link, reward: eligibility.reward })
}

fn finish(app: &mut App, command: &'static str, renamed: bool, finish: Finish) {
    app.misc_panel = None;
    if matches!(command, "usage-credits" | "extra-usage" | "upgrade" | "rate-limit-options") {
        let api = app.rt.api.clone();
        let model = app.model.clone();
        tokio::spawn(async move { crate::auto_resume::recheck(&api, &model).await });
    }
    let lead = |text: String| {
        if !renamed {
            text
        } else if text.is_empty() {
            usage_credits::RENAMED.to_string()
        } else {
            format!("{}\n\n{text}", usage_credits::RENAMED)
        }
    };
    match finish {
        Finish::Result(text) => {
            let text = lead(text);
            memory_panel::record_local(app, command, &text);
            app.items.push(UiItem::DialogResult(text));
        }
        Finish::System(text) => {
            let text = lead(text);
            memory_panel::record_local(app, command, &text);
            app.items.push(UiItem::CommandResult(text));
        }
        Finish::Login(starting_message) => {
            login_dialog::open_following(app, command, starting_message, renamed.then_some(usage_credits::RENAMED));
        }
        Finish::Skip => {
            if matches!(app.items.last(), Some(UiItem::User(text)) if text.starts_with('/')) {
                app.items.pop();
            }
        }
    }
    app.repin();
}

pub(super) fn service(app: &mut App) {
    let Some(MiscPanel::Account(dialog)) = app.misc_panel.as_mut() else { return };
    if let Some(View::Purchase(flow)) = dialog.view.as_mut() {
        let (command, renamed) = (dialog.command, dialog.renamed);
        match flow.service() {
            super::purchase::Outcome::Stay => {}
            super::purchase::Outcome::Moved => app.repin(),
            super::purchase::Outcome::Done(text) => finish(app, command, renamed, text.map_or(Finish::Skip, Finish::Result)),
            super::purchase::Outcome::Purchased(text) => finish(app, command, renamed, Finish::Result(text)),
        }
        return;
    }
    if let Some(View::Passes(Passes { state })) = &mut dialog.view {
        if let PassesState::Loading(receiver) = state {
            match receiver.try_recv() {
                Ok(Some(loaded)) => *state = PassesState::Available(loaded),
                Ok(None) | Err(oneshot::error::TryRecvError::Closed) => *state = PassesState::Unavailable,
                Err(oneshot::error::TryRecvError::Empty) => return,
            }
            app.repin();
        }
        return;
    }
    let Some(receiver) = dialog.pending.as_mut() else { return };
    let step = match receiver.try_recv() {
        Ok(step) => step,
        Err(oneshot::error::TryRecvError::Empty) => return,
        Err(oneshot::error::TryRecvError::Closed) => {
            app.misc_panel = None;
            app.repin();
            return;
        }
    };
    dialog.pending = None;
    let (command, renamed) = (dialog.command, dialog.renamed);
    match step {
        Step::Open(view) => {
            dialog.view = Some(view);
            app.repin();
        }
        Step::Finish(done) => finish(app, command, renamed, done),
    }
}

pub(super) fn key(app: &mut App, key: KeyEvent) {
    let Some(MiscPanel::Account(dialog)) = app.misc_panel.as_mut() else { return };
    if dialog.pending.is_some() {
        return;
    }
    let (command, renamed) = (dialog.command, dialog.renamed);
    if let Some(View::Purchase(flow)) = dialog.view.as_mut() {
        match flow.key(key) {
            super::purchase::Outcome::Done(text) => finish(app, command, renamed, text.map_or(Finish::Skip, Finish::Result)),
            _ => app.repin(),
        }
        return;
    }
    let plain = !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);
    let mut pending = None;
    let done = match dialog.view.as_mut() {
        None => None,
        Some(View::Privacy(privacy)) => match key.code {
            KeyCode::Esc => match &privacy.refused {
                Some((_, close)) => Some(Finish::Result(close.clone())),
                None => {
                    pending = working(privacy_close(privacy.login.clone()));
                    None
                }
            },
            KeyCode::Tab | KeyCode::Enter | KeyCode::Char(' ') if plain && !privacy.domain_excluded && privacy.refused.is_none() => {
                privacy.enabled = !privacy.enabled;
                let (enabled, domain_excluded, login) = (privacy.enabled, privacy.domain_excluded, privacy.login.clone());
                pending = working(async move {
                    let refused = confirmed_save(&login, enabled).await.err();
                    let enabled = if refused.is_some() { !enabled } else { enabled };
                    Step::Open(View::Privacy(Privacy { enabled, domain_excluded, login, refused }))
                });
                None
            }
            _ => None,
        },
        Some(View::Terms(terms)) => {
            let count = terms.options.len();
            let chosen = match crate::tui::panel::select_code(key.code) {
                KeyCode::Esc => Some(None),
                KeyCode::Up => {
                    terms.focus = (terms.focus + count - 1) % count;
                    None
                }
                KeyCode::Down => {
                    terms.focus = (terms.focus + 1) % count;
                    None
                }
                KeyCode::Enter => Some(Some(terms.options[terms.focus].1)),
                KeyCode::Char(digit @ '1'..='9') if plain && (digit as usize - '1' as usize) < count => {
                    Some(Some(terms.options[digit as usize - '1' as usize].1))
                }
                _ => None,
            };
            match chosen {
                None => None,
                Some(None | Some(TermsChoice::Defer)) => Some(Finish::System(PRIVACY_DISMISSED.into())),
                Some(Some(choice)) => {
                    let enabled = matches!(choice, TermsChoice::OptIn);
                    let login = terms.login.clone();
                    pending = working(async move {
                        match confirmed_save(&login, enabled).await {
                            Ok(()) => privacy_close(login).await,
                            Err((problem, close)) => Step::Open(View::Refused { problem, close }),
                        }
                    });
                    None
                }
            }
        }
        Some(View::Refused { close, .. }) => (key.code == KeyCode::Esc).then(|| Finish::Result(close.clone())),
        Some(View::Passes(passes)) => match key.code {
            KeyCode::Esc => Some(Finish::System(PASSES_DISMISSED.into())),
            KeyCode::Enter if plain => match &passes.state {
                PassesState::Available(Loaded { link: Some(link), .. }) => {
                    let _ = crate::tui::write_osc52(link);
                    Some(Finish::Result(LINK_COPIED.into()))
                }
                _ => None,
            },
            _ => None,
        },
        Some(View::Purchase(_)) => None,
        Some(View::Admin(admin)) => match key.code {
            KeyCode::Esc => Some(Finish::Result(NO_REQUEST.into())),
            KeyCode::Up | KeyCode::Down | KeyCode::Tab => {
                admin.focus = 1 - admin.focus;
                None
            }
            KeyCode::Enter if admin.focus == 1 => Some(Finish::Result(NO_REQUEST.into())),
            KeyCode::Enter => {
                admin.sending = true;
                let extra = admin.extra.clone();
                pending = working(async move {
                    Step::Finish(Finish::Result(usage_credits::request_from_admin(extra.as_ref()).await))
                });
                None
            }
            _ => None,
        },
    };
    if pending.is_some() {
        dialog.pending = pending;
    }
    match done {
        Some(done) => finish(app, command, renamed, done),
        None => app.repin(),
    }
}

fn professional_blue(theme_name: &str, theme: &Theme) -> Color {
    if crate::system_theme::resolve(theme_name) == "light-ansi" {
        return ansi_color("blueBright");
    }
    if matches!(theme.suggestion, Color::Rgb(..)) { Color::Rgb(106, 155, 204) } else { color(106, 155, 204) }
}

fn rich(out: &mut Vec<Line<'static>>, indent: &str, pieces: &[(&str, Style)], cap: usize, pad_to: Option<usize>) {
    let mut plain = String::new();
    let mut styles: Vec<Style> = Vec::new();
    for (text, style) in pieces {
        plain.push_str(text);
        styles.extend(std::iter::repeat_n(*style, text.chars().count()));
    }
    let chars: Vec<char> = plain.chars().collect();
    let mut at = 0;
    for row in wrap(&plain, cap) {
        let row_chars: Vec<char> = row.chars().collect();
        while at < chars.len() && !chars[at..].starts_with(&row_chars) {
            at += 1;
        }
        let mut spans = vec![Span::raw(indent.to_string())];
        let mut run = String::new();
        let mut run_style = Style::default();
        for (offset, ch) in row_chars.iter().enumerate() {
            let style = styles.get(at + offset).copied().unwrap_or_default();
            if style != run_style && !run.is_empty() {
                spans.push(Span::styled(std::mem::take(&mut run), run_style));
            }
            run_style = style;
            run.push(*ch);
        }
        at += row_chars.len();
        if let Some(width) = pad_to {
            run.push_str(&" ".repeat(width.saturating_sub(row.width())));
        }
        if !run.is_empty() {
            spans.push(Span::styled(run, run_style));
        }
        out.push(Line::from(spans));
    }
}

fn terms_text(grace: bool, width: usize) -> Vec<Line<'static>> {
    let plain = Style::default();
    let bold = plain.add_modifier(Modifier::BOLD);
    let mut out = Vec::new();
    let pad = Some(width);
    if grace {
        rich(&mut out, "", &[
            ("An update to our Consumer Terms and Privacy Policy will take effect on ", plain),
            ("October 8, 2025", bold),
            (". You can accept the updated terms today.", plain),
        ], width, pad);
        out.push(Line::default());
        rich(&mut out, "", &[("What's changing?", plain)], width, pad);
        let help = format!("\u{2014} Allow the use of your chats and coding sessions to train and improve Anthropic AI models. Change anytime in your Privacy Settings ({PRIVACY_URL}).");
        rich(&mut out, " ", &[("\u{b7} ", plain), ("Help improve our AI models ", bold), (help.as_str(), plain)], width.saturating_sub(1), Some(width.saturating_sub(1)));
        rich(&mut out, " ", &[
            ("\u{b7} ", plain),
            ("Updates to data retention ", bold),
            ("\u{2014} To help us improve our AI models and safety protections, we're extending data retention to 5 years.", plain),
        ], width.saturating_sub(1), Some(width.saturating_sub(1)));
    } else {
        rich(&mut out, "", &[("We've updated our Consumer Terms and Privacy Policy.", plain)], width, pad);
        out.push(Line::default());
        rich(&mut out, "", &[("What's changing?", plain)], width, pad);
        out.push(Line::default());
        rich(&mut out, "", &[("Help improve our AI models", bold)], width, pad);
        rich(&mut out, "", &[(
            "Allow the use of your chats and coding sessions to train and improve Anthropic AI models. You can change this anytime in Privacy Settings",
            plain,
        )], width, pad);
        rich(&mut out, "", &[(PRIVACY_URL, plain)], width, pad);
        out.push(Line::default());
        rich(&mut out, "", &[("How this affects data retention", bold)], width, pad);
        rich(&mut out, "", &[(
            "Turning ON the improve Claude setting extends data retention from 30 days to 5 years. Turning it OFF keeps the default 30-day data retention. Delete data anytime.",
            plain,
        )], width, pad);
    }
    out.push(Line::default());
    rich(&mut out, "", &[(LEARN_MORE, plain)], width, pad);
    out
}

pub(super) fn option_rows(out: &mut Vec<Line<'static>>, labels: &[&str], focus: usize, indexes: bool, theme: &Theme) {
    let accent = Style::default().fg(theme.suggestion);
    for (index, label) in labels.iter().enumerate() {
        let focused = index == focus;
        let mut spans = vec![
            Span::raw("  "),
            if focused { Span::styled("\u{276f}", accent) } else { Span::raw(" ") },
            Span::raw(" "),
        ];
        if indexes {
            spans.push(Span::styled(format!("{}. ", index + 1), theme.dim_style()));
        }
        spans.push(Span::styled(label.to_string(), if focused { accent } else { Style::default() }));
        out.push(Line::from(spans));
    }
}

pub(super) fn spinner_row(message: &str, theme: &Theme) -> Line<'static> {
    Line::from(vec![
        Span::styled(crate::tui::mcp_panel::spinner_frame(), Style::default().fg(theme.text)),
        Span::raw(" "),
        Span::raw(format!(" {message}")),
    ])
}

impl Dialog {
    pub fn lines(&self, width: usize, theme_name: &str, theme: &Theme) -> Vec<Line<'static>> {
        let mut out = Vec::new();
        let Some(view) = &self.view else { return out };
        if self.renamed {
            out.push(Line::from(Span::styled(usage_credits::RENAMED, theme.dim_style())));
        }
        if let View::Admin(Admin { sending: true, .. }) = view {
            out.push(Line::default());
            out.push(spinner_row("Sending request to your admin\u{2026}", theme));
            return out;
        }
        let inner = width.saturating_sub(4).max(1);
        let dim = theme.dim_style();
        match view {
            View::Privacy(privacy) => {
                out.extend(head(width, "Data privacy", professional_blue(theme_name, theme)));
                out.push(Line::default());
                wrapped(&mut out, "  ", account::PRIVACY_REVIEW, inner, Style::default());
                out.push(Line::default());
                let (value, style) = if privacy.domain_excluded {
                    ("false (for emails with your domain)", Style::default().fg(theme.error))
                } else if privacy.enabled {
                    ("true", Style::default().fg(theme.success))
                } else {
                    ("false", Style::default().fg(theme.error))
                };
                let label = "Help improve our AI models";
                out.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled(format!("{label:<44}"), Style::default().add_modifier(Modifier::BOLD)),
                    Span::styled(value, style),
                ]));
                let problem = privacy.refused.as_ref().map(|(problem, _)| problem.as_str());
                login_dialog::problem_rows(&mut out, "  ", problem, width, theme);
                out.push(Line::default());
                let (guide_text, escape) = if privacy.domain_excluded || privacy.refused.is_some() {
                    ("Esc to close", Escape::Named("close"))
                } else {
                    ("Enter/Tab/Space to toggle \u{b7} Esc to cancel", Escape::Cancel)
                };
                out.push(guide(guide_text, escape, theme));
            }
            View::Refused { problem, .. } => {
                out.extend(head(width, "Help improve our AI models", professional_blue(theme_name, theme)));
                out.push(Line::default());
                login_dialog::problem_rows(&mut out, "  ", Some(problem), width, theme);
                out.push(Line::default());
                out.push(guide("Esc to close", Escape::Named("close"), theme));
            }
            View::Terms(terms) => {
                let blue = professional_blue(theme_name, theme);
                out.extend(head(width, "Updates to Consumer Terms and Policies", blue));
                out.push(Line::default());
                let art_width = NEW_TERMS.iter().map(|row| row.width()).max().unwrap_or(0);
                let text_width = inner.saturating_sub(art_width).max(1);
                let text = terms_text(terms.grace, text_width);
                for row in 0..text.len().max(NEW_TERMS.len()) {
                    let mut spans = vec![Span::raw("  ")];
                    match text.get(row) {
                        Some(line) if line.spans.is_empty() => spans.push(Span::raw(" ".repeat(text_width))),
                        Some(line) => spans.extend(line.spans.iter().cloned()),
                        None => spans.push(Span::raw(" ".repeat(text_width))),
                    }
                    if let Some(art) = NEW_TERMS.get(row) {
                        spans.push(Span::styled(*art, Style::default().fg(blue)));
                    }
                    out.push(Line::from(spans));
                }
                out.push(Line::default());
                out.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled("Please select how you'd like to continue", Style::default().add_modifier(Modifier::BOLD)),
                ]));
                wrapped(&mut out, "  ", "Your choice takes effect immediately upon confirmation.", inner, Style::default());
                out.push(Line::default());
                let labels: Vec<&str> = terms.options.iter().map(|(label, _)| *label).collect();
                option_rows(&mut out, &labels, terms.focus, true, theme);
                out.push(Line::default());
                out.push(guide("Enter to confirm \u{b7} Esc to cancel", Escape::Cancel, theme));
            }
            View::Passes(passes) => {
                out.push(Line::from(Span::styled("\u{2500}".repeat(width), dim)));
                match &passes.state {
                    PassesState::Loading(_) => {
                        out.push(Line::from(vec![Span::raw("  "), Span::styled("Loading guest pass information\u{2026}", dim)]));
                        out.push(Line::default());
                        out.push(guide("Esc to cancel", Escape::Cancel, theme));
                    }
                    PassesState::Unavailable => {
                        out.push(Line::from("  Guest passes are not currently available."));
                        out.push(Line::default());
                        out.push(guide("Esc to cancel", Escape::Cancel, theme));
                    }
                    PassesState::Available(loaded) => {
                        let left = loaded.passes.iter().filter(|pass| pass.available).count();
                        out.push(Line::from(vec![
                            Span::raw("  "),
                            Span::styled(format!("Guest passes \u{b7} {left} left"), Style::default().fg(theme.suggestion)),
                        ]));
                        out.push(Line::default());
                        out.extend(pass_cards(&loaded.passes, theme));
                        if let Some(link) = &loaded.link {
                            out.push(Line::default());
                            wrapped(&mut out, "    ", link, inner.saturating_sub(2).max(1), Style::default());
                        }
                        out.push(Line::default());
                        let lead = match &loaded.reward {
                            Some(reward) => format!("Share a free week of Claude Code with friends. If they love it and subscribe, you'll get {reward} in usage credits to keep building. "),
                            None => "Share a free week of Claude Code with friends. ".to_string(),
                        };
                        wrapped(&mut out, "    ", &format!("{lead}Terms apply."), inner.saturating_sub(2).max(1), dim);
                        out.push(Line::default());
                        out.push(guide("Enter to copy link \u{b7} Esc to cancel", Escape::Cancel, theme));
                    }
                }
            }
            View::Admin(admin) => {
                let ask = usage_credits::ask(admin.extra.as_ref());
                out.extend(head(width, "Request usage credits from your admin", theme.suggestion));
                out.push(Line::default());
                wrapped(&mut out, "  ", &format!("This will send a request to your organization's admins to {ask}."), inner, Style::default());
                out.push(Line::default());
                wrapped(&mut out, "  ", "Only send this if you're running into usage limits \u{2014} your admins are notified and review each request.", inner, dim);
                out.push(Line::default());
                option_rows(&mut out, &["Send request", "Cancel"], admin.focus, false, theme);
                out.push(Line::default());
                out.push(guide(&crate::keybindings::confirm_guide(), Escape::Cancel, theme));
            }
            View::Purchase(flow) => out.extend(flow.lines(width, theme_name, theme)),
        }
        out
    }
}

fn pass_cards(passes: &[PassStatus], theme: &Theme) -> Vec<Line<'static>> {
    let mut order: Vec<&PassStatus> = passes.iter().collect();
    order.sort_by_key(|pass| !pass.available);
    let dim = theme.dim_style();
    let mut rows: [Vec<Span<'static>>; 3] = [vec![Span::raw("    ")], vec![Span::raw("    ")], vec![Span::raw("    ")]];
    for pass in order.into_iter().take(3) {
        if pass.available {
            rows[0].push(Span::raw("\u{250c}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2510} "));
            rows[1].push(Span::raw(" ) CC "));
            rows[1].push(Span::styled("\u{273b}", Style::default().fg(theme.accent)));
            rows[1].push(Span::raw(" \u{250a} (  "));
            rows[2].push(Span::raw("\u{2514}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2518} "));
        } else {
            rows[0].push(Span::styled("\u{250c}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2571}", dim));
            rows[0].push(Span::raw(" "));
            rows[1].push(Span::styled(" ) CC \u{273b} \u{250a}\u{2571}", dim));
            rows[1].push(Span::raw("  "));
            rows[2].push(Span::styled("\u{2514}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2571}", dim));
            rows[2].push(Span::raw("   "));
        }
    }
    rows.into_iter()
        .map(|mut spans| {
            let trimmed = spans.last().map(|last| last.content.trim_end().to_string()).unwrap_or_default();
            if trimmed.is_empty() && spans.len() > 1 {
                spans.pop();
            } else if let Some(last) = spans.last_mut() {
                last.content = trimmed.into();
            }
            Line::from(spans)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(lines: &[Line]) -> Vec<String> {
        lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>()).collect()
    }

    #[test]
    fn a_save_refused_for_a_changed_sign_in_says_so_under_the_setting() {
        let theme = Theme::for_name("dark");
        let refusal = account::save_refusal(account::LoginCheck::Changed);
        let privacy = Dialog {
            command: "privacy-settings",
            renamed: false,
            view: Some(View::Privacy(Privacy {
                enabled: false,
                domain_excluded: false,
                login: account::OpenedLogin::of(None, None),
                refused: Some(refusal.clone()),
            })),
            pending: None,
        };
        let rows = plain(&privacy.lines(80, "dark", &theme));
        let at = rows.iter().position(|row| row.starts_with("  Help improve our AI models")).expect("the setting row");
        assert_eq!(
            rows[at..],
            [
                format!("  {:<44}false", "Help improve our AI models"),
                "  \u{2718} Couldn't save your choice.".to_string(),
                "    Please try again.".to_string(),
                "    The signed-in account changed.".to_string(),
                String::new(),
                "  Esc to close".to_string(),
            ]
        );
        let terms = Dialog {
            command: "privacy-settings",
            renamed: false,
            view: Some(View::Refused { problem: refusal.0, close: refusal.1 }),
            pending: None,
        };
        let rows = plain(&terms.lines(80, "dark", &theme));
        assert_eq!(
            rows[1..],
            [
                "  Help improve our AI models",
                "",
                "  \u{2718} Couldn't save your choice.",
                "    Please try again.",
                "    The signed-in account changed.",
                "",
                "  Esc to close",
            ]
        );
    }
}
