use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::login_dialog::{code_field, copy_url, sign_in_link, CodeField, Copied, COPIED_FOR, PASTE_LABEL, SIGN_IN_LEAD};
use super::markdown::Theme;
use super::misc_panels::wrap;
use crate::design_login::{ScreenFlow, ScreenReport};

const STANDALONE_NOTE: &str = "This sign-in is only for standalone Claude Design (claude.ai/design). It goes away when standalone closes, by December 14, 2026. Until then it still works, so sign in if /design-sync or /design consent sent you here.";
const DETAILS_URL: &str = "https://support.claude.com/en/articles/17440474";
const CANCELLED: &str = "Design login cancelled.";
const INTRO: &str = "Authorize design-system access (read and write your organization's claude.ai/design projects) with your claude.ai account. This is separate from this session's authentication and changes nothing else.";
const REPLACES: &str = "A design credential is already stored \u{2014} completing this flow replaces it.";
const AUTHORIZED_ROW: &str = "Design-system access authorized. /design-sync can now reach your claude.ai/design projects.";
const REVEAL_AFTER: Duration = Duration::from_secs(3);
const CLOSE_AFTER: Duration = Duration::from_millis(1500);
const RETRY_AFTER: Duration = Duration::from_millis(500);

fn authorized() -> String {
    format!("Design-system access authorized.\n{STANDALONE_NOTE} Details: {DETAILS_URL}")
}

enum Status {
    Starting,
    Waiting { url: String, paste_problem: Option<&'static str> },
    Processing,
    Success { close_at: Instant },
    Error { message: String, retry: bool },
    AboutToRetry { at: Instant },
}

pub(super) enum Outcome {
    Stay,
    Done(String),
}

pub(super) struct Screen {
    status: Status,
    flow: Option<ScreenFlow>,
    had_credential: bool,
    paste_from: Option<Instant>,
    code_received: bool,
    typed: CodeField,
    copied: Option<(Copied, Instant)>,
}

impl Screen {
    pub(super) fn open() -> Screen {
        let mut screen = Screen::idle(crate::design_login::stored_credential().is_some());
        screen.start();
        screen
    }

    fn idle(had_credential: bool) -> Screen {
        Screen { status: Status::Starting, flow: None, had_credential, paste_from: None, code_received: false, typed: CodeField::default(), copied: None }
    }

    fn start(&mut self) {
        self.status = Status::Starting;
        self.paste_from = None;
        self.code_received = false;
        self.copied = None;
        self.flow = Some(crate::design_login::start_screen_flow());
    }

    fn show_paste(&self) -> bool {
        self.paste_from.is_some_and(|at| Instant::now() >= at)
    }

    pub(super) fn service(&mut self) -> Outcome {
        let mut reports = Vec::new();
        if let Some(flow) = self.flow.as_mut() {
            while let Ok(report) = flow.reports.try_recv() {
                reports.push(report);
            }
        }
        for report in reports {
            self.report(report, Instant::now());
        }
        if self.copied.is_some_and(|(via, at)| via == Copied::Native && at.elapsed() >= COPIED_FOR) {
            self.copied = None;
        }
        match &self.status {
            Status::Success { close_at } if Instant::now() >= *close_at => return Outcome::Done(authorized()),
            Status::AboutToRetry { at } if Instant::now() >= *at => self.start(),
            _ => {}
        }
        Outcome::Stay
    }

    fn report(&mut self, report: ScreenReport, now: Instant) {
        match report {
            ScreenReport::Waiting(url) => {
                let wait = if super::login_dialog::no_browser() { Duration::ZERO } else { REVEAL_AFTER };
                self.paste_from = Some(now + wait);
                self.status = Status::Waiting { url: crate::oauth::sign_in_link(&url), paste_problem: None };
            }
            ScreenReport::CodeReceived => self.code_received = true,
            ScreenReport::Processing => self.status = Status::Processing,
            ScreenReport::Saved => {
                self.flow = None;
                self.status = Status::Success { close_at: now + CLOSE_AFTER };
            }
            ScreenReport::Failed { message, retry } => {
                self.flow = None;
                self.status = Status::Error { message, retry };
            }
        }
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> Outcome {
        let ctrl = key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);
        match &self.status {
            Status::Success { .. } => return Outcome::Done(authorized()),
            Status::Error { retry, .. } => {
                if key.code == KeyCode::Enter && *retry {
                    self.typed.clear();
                    self.status = Status::AboutToRetry { at: Instant::now() + RETRY_AFTER };
                    return Outcome::Stay;
                }
                return Outcome::Done(CANCELLED.into());
            }
            _ => {}
        }
        if key.code == KeyCode::Esc || ctrl && matches!(key.code, KeyCode::Char('c' | 'd')) {
            self.flow = None;
            return Outcome::Done(CANCELLED.into());
        }
        if !matches!(self.status, Status::Waiting { .. }) || !self.show_paste() || self.code_received {
            return Outcome::Stay;
        }
        if key.code == KeyCode::Enter {
            self.submit();
        } else if self.typed.key(&key) {
            self.typed_changed();
        }
        Outcome::Stay
    }

    pub(super) fn paste(&mut self, text: &str) {
        if matches!(self.status, Status::Waiting { .. }) && self.show_paste() && !self.code_received {
            self.typed.insert(text);
            self.typed_changed();
        }
    }

    fn submit(&mut self) {
        let typed = self.typed.text();
        self.typed.clear();
        if typed.trim().is_empty() {
            return;
        }
        let Status::Waiting { url, paste_problem } = &mut self.status else { return };
        match crate::oauth::parse_pasted_code(&typed) {
            Ok((code, _)) => {
                if let Some(flow) = &self.flow {
                    flow.paste_code(code);
                }
            }
            Err(problem) => {
                *paste_problem = Some(problem);
                crate::skills::debug_log_at("DEBUG", &format!("Design login: invalid pasted code for {url}"));
            }
        }
    }

    fn typed_changed(&mut self) {
        let Status::Waiting { url, .. } = &self.status else { return };
        if self.typed.only_c() {
            self.typed.clear();
            self.copied = Some((copy_url(url), Instant::now()));
        }
    }

    pub(super) fn lines(&self, width: usize, theme: &Theme, fullscreen: bool) -> Vec<Line<'static>> {
        let width = width.max(1);
        let dim = theme.dim_style();
        let mut blocks: Vec<Vec<Line<'static>>> = Vec::new();
        let success = matches!(self.status, Status::Success { .. });
        if !success {
            blocks.push(vec![Line::from(Span::styled("Design login", Style::default().add_modifier(Modifier::BOLD)))]);
            blocks.push(styled_rows(INTRO, width, dim));
            if self.had_credential {
                blocks.push(styled_rows(REPLACES, width, dim));
            }
            blocks.push(standalone_note(width, theme));
        }
        match &self.status {
            Status::Starting => blocks.push(vec![spinner("Starting design login\u{2026}", theme)]),
            Status::AboutToRetry { .. } => blocks.push(vec![spinner("Retrying\u{2026}", theme)]),
            Status::Processing => blocks.push(vec![spinner("Saving design credential\u{2026}", theme)]),
            Status::Waiting { url, paste_problem } => {
                blocks.push(vec![spinner("Waiting for browser authorization\u{2026}", theme)]);
                if self.show_paste() {
                    let problem = paste_problem.filter(|_| !self.code_received && !self.typed.has_code());
                    let mut rows = Vec::new();
                    sign_in_link(&mut rows, "", SIGN_IN_LEAD, url, self.copied, width, theme, fullscreen && problem.is_none());
                    rows.push(Line::default());
                    code_field(&mut rows, "", PASTE_LABEL, &self.typed, true, problem, width, theme);
                    blocks.push(rows);
                }
            }
            Status::Success { .. } => {
                let mut rows = status_rows(Style::default().fg(theme.success), "\u{2714}", AUTHORIZED_ROW, width);
                rows.extend(standalone_note(width, theme));
                blocks.push(rows);
            }
            Status::Error { message, retry } => {
                blocks.push(status_rows(Style::default().fg(theme.error), "\u{2718}", message, width));
                let hint = if *retry { "Press Enter to retry, or any other key to cancel." } else { "Press any key to close." };
                blocks.push(styled_rows(hint, width, dim));
            }
        }
        if !matches!(self.status, Status::Success { .. } | Status::Error { .. }) {
            blocks.push(vec![Line::from(Span::styled("Esc to cancel", dim))]);
        }
        let mut out = Vec::new();
        for (index, block) in blocks.into_iter().enumerate() {
            if index > 0 {
                out.push(Line::default());
            }
            out.extend(block);
        }
        out
    }
}

impl super::App {
    pub(super) fn open_design_login(&mut self) {
        self.misc_panel = Some(super::misc_panels::MiscPanel::DesignLogin(Box::new(Screen::open())));
    }

    pub(super) fn design_login_done(&mut self, text: String) {
        self.misc_panel = None;
        super::memory_panel::record_local(self, "design-login", &text);
        self.items.push(super::UiItem::CommandResult(text));
    }

    pub(super) fn design_login_paste(&mut self, text: &str) -> bool {
        let Some(super::misc_panels::MiscPanel::DesignLogin(screen)) = self.misc_panel.as_mut() else { return false };
        screen.paste(text);
        true
    }
}

fn styled_rows(text: &str, width: usize, style: Style) -> Vec<Line<'static>> {
    wrap(text, width).into_iter().map(|row| Line::from(Span::styled(row, style))).collect()
}

fn spinner(message: &str, theme: &Theme) -> Line<'static> {
    Line::from(vec![
        Span::styled(super::login_dialog::spinner_glyph(), Style::default().fg(theme.text)),
        Span::raw(" "),
        Span::raw(message.to_string()),
    ])
}

fn status_rows(style: Style, icon: &str, text: &str, width: usize) -> Vec<Line<'static>> {
    let cap = width.saturating_sub(2).max(1);
    wrap(text, cap)
        .into_iter()
        .enumerate()
        .map(|(index, row)| {
            let lead = if index == 0 { Span::styled(format!("{icon} "), style) } else { Span::raw("  ") };
            Line::from(vec![lead, Span::styled(row, style)])
        })
        .collect()
}

fn standalone_note(width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let style = Style::default().fg(theme.warning);
    let link = crate::ansi::register_link(DETAILS_URL).map(crate::ansi::link_style).unwrap_or_default();
    let mut rows = status_rows(style, "\u{26a0}", &format!("{STANDALONE_NOTE} Details: {DETAILS_URL}"), width);
    for row in &mut rows {
        let Some(text) = row.spans.pop().map(|span| span.content.into_owned()) else { continue };
        match text.find(DETAILS_URL) {
            Some(at) => {
                row.spans.push(Span::styled(text[..at].to_string(), style));
                row.spans.push(Span::styled(DETAILS_URL, style.patch(link)));
                row.spans.push(Span::styled(text[at + DETAILS_URL.len()..].to_string(), style));
            }
            None => row.spans.push(Span::styled(text, style)),
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(lines: &[Line]) -> Vec<String> {
        lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>().trim_end().to_string()).collect()
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn waiting(screen: &mut Screen) {
        screen.report(ScreenReport::Waiting("https://claude.ai/oauth/authorize?code=true".into()), Instant::now() - REVEAL_AFTER);
    }

    #[test]
    fn the_waiting_screen_shows_the_intro_the_address_and_a_masked_field() {
        let theme = Theme::for_name("dark");
        let mut screen = Screen::idle(true);
        waiting(&mut screen);
        screen.paste("abc");
        let rows = plain(&screen.lines(400, &theme, false));
        let url = crate::oauth::sign_in_link("https://claude.ai/oauth/authorize?code=true");
        assert_eq!(
            rows,
            [
                "Design login".to_string(),
                String::new(),
                INTRO.into(),
                String::new(),
                REPLACES.into(),
                String::new(),
                format!("\u{26a0} {STANDALONE_NOTE} Details: {DETAILS_URL}"),
                String::new(),
                format!("{} Waiting for browser authorization\u{2026}", super::super::login_dialog::spinner_glyph()),
                String::new(),
                "Browser didn't open? Use the URL below to sign in (c to copy)".into(),
                String::new(),
                url,
                String::new(),
                "Paste code here if prompted".into(),
                "> ***".into(),
                String::new(),
                "Esc to cancel".into(),
            ]
        );
    }

    #[test]
    fn a_refused_paste_says_why_and_a_code_goes_to_the_sign_in() {
        let theme = Theme::for_name("dark");
        let mut screen = Screen::idle(false);
        waiting(&mut screen);
        screen.paste("https://claude.ai/x");
        assert!(matches!(screen.key(key(KeyCode::Enter)), Outcome::Stay));
        let problem = crate::oauth::parse_pasted_code("https://claude.ai/x").unwrap_err();
        assert!(matches!(screen.status, Status::Waiting { paste_problem: Some(shown), .. } if shown == problem));
        assert!(screen.typed.is_empty());
        let rows = plain(&screen.lines(400, &theme, false));
        let (lead, _) = problem.split_once(". ").unwrap();
        assert!(rows.iter().any(|row| row == &format!("\u{2718} {lead}.")), "{rows:?}");
        screen.paste("x");
        assert!(!plain(&screen.lines(400, &theme, false)).iter().any(|row| row.starts_with('\u{2718}')));
        screen.typed.clear();
        screen.paste("abc#state");
        assert!(matches!(screen.key(key(KeyCode::Enter)), Outcome::Stay));
        assert!(screen.typed.is_empty());
        assert!(matches!(screen.status, Status::Waiting { .. }));
    }

    #[test]
    fn an_error_retries_on_enter_and_cancels_on_anything_else() {
        let theme = Theme::for_name("dark");
        let mut screen = Screen::idle(false);
        screen.report(ScreenReport::Failed { message: "Request failed with status code 500".into(), retry: true }, Instant::now());
        let rows = plain(&screen.lines(400, &theme, false));
        assert_eq!(rows[rows.len() - 3..], ["\u{2718} Request failed with status code 500", "", "Press Enter to retry, or any other key to cancel."]);
        assert!(!rows.contains(&"Esc to cancel".to_string()));
        assert!(matches!(screen.key(key(KeyCode::Enter)), Outcome::Stay));
        assert!(matches!(screen.status, Status::AboutToRetry { .. }));
        assert_eq!(plain(&screen.lines(400, &theme, false)).iter().filter(|row| row.ends_with("Retrying\u{2026}")).count(), 1);

        let mut screen = Screen::idle(false);
        screen.report(ScreenReport::Failed { message: "This Claude Design account is on hold and can't sign in.".into(), retry: false }, Instant::now());
        assert_eq!(plain(&screen.lines(400, &theme, false)).last().map(String::as_str), Some("Press any key to close."));
        assert!(matches!(screen.key(key(KeyCode::Enter)), Outcome::Done(text) if text == CANCELLED));
    }

    #[test]
    fn success_closes_with_the_authorization_note() {
        let theme = Theme::for_name("dark");
        let mut screen = Screen::idle(false);
        assert!(matches!(screen.key(key(KeyCode::Esc)), Outcome::Done(text) if text == CANCELLED));
        let mut screen = Screen::idle(false);
        screen.report(ScreenReport::Saved, Instant::now());
        assert_eq!(
            plain(&screen.lines(400, &theme, false)),
            [format!("\u{2714} {AUTHORIZED_ROW}"), format!("\u{26a0} {STANDALONE_NOTE} Details: {DETAILS_URL}")]
        );
        assert!(matches!(screen.key(key(KeyCode::Char('x'))), Outcome::Done(text) if text == authorized()));
        assert_eq!(
            authorized(),
            "Design-system access authorized.\nThis sign-in is only for standalone Claude Design (claude.ai/design). It goes away when standalone closes, by December 14, 2026. Until then it still works, so sign in if /design-sync or /design consent sent you here. Details: https://support.claude.com/en/articles/17440474"
        );
    }
}
