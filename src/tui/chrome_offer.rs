use std::io::IsTerminal;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::backend::CrosstermBackend;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::{Frame, Terminal};
use tokio::sync::oneshot;

use crate::chrome::OfferStep;
use crate::onboarding::{gate_theme, screen_gate_palette, wrap, ExitPresses};
use crate::permissions::Mode;

const OFFER_TITLE: &str = "Claude in Chrome extension detected";
const OFFER_BODY: &str = "Claude will use your Chrome browser by default \u{2014} navigating sites, filling forms, and capturing screenshots in your existing session.";
const DONT_ASK_NOTE: &str = "This session is in Don't Ask mode, so browser actions that need approval are skipped rather than prompted.";
const AUTO_NOTE: &str = "This session is in Auto mode, which checks routine browser actions \u{2014} you are only prompted when it is unsure.";
const PROMPT_NOTE: &str = "Browser actions still go through Claude's regular permission prompts before they run.";
const TURN_OFF: &str = "Turn browser tools off for future sessions with";
const OFFER_OPTIONS: [&str; 2] = ["No, keep browser tools off", "Yes, use my browser"];

const NOTICE_TITLE: &str = "Claude in Chrome";
const ABOUT: &str = "Claude can use Chrome through its extension: open sites, fill forms, take screenshots, record GIFs, and read console logs and network requests.";
const REQUIRES: &str = "Requires the Chrome extension. Get started at";
const ASKS_FIRST: &str = "Claude Code asks before Claude browses, clicks, or types on a site, unless your permission mode or a rule in /permissions answers for you. Sites you approved in the extension don't carry over.";
const DOCS_URL: &str = "https://code.claude.com/docs/en/chrome";

const REFUSE_WINDOW: Duration = Duration::from_millis(250);

type Term = Terminal<CrosstermBackend<crate::ansi::AnsiStdout>>;

pub(super) async fn setup_screens(mode: Mode) -> Result<bool> {
    if crate::chrome::onboarding_due() {
        let mut notice = Gate::new(Kind::Notice { installed: false, detecting: Some(detect()) });
        crate::chrome::complete_onboarding();
        if show(&mut notice).await?.is_none() {
            return Ok(false);
        }
    }
    if !crate::chrome::offer_due() {
        return Ok(true);
    }
    let accepted = match crate::chrome::offer_step().await {
        OfferStep::Skip => false,
        OfferStep::Recorded(accepted) => accepted,
        OfferStep::Show => {
            let now = Instant::now();
            let mut offer = Gate::new(Kind::Offer { mode, choice: 0, opened: now, refused: None, held_since: now, settled: false });
            match show(&mut offer).await? {
                Some(accepted) => accepted,
                None => return Ok(false),
            }
        }
    };
    if accepted {
        crate::chrome::accept_offer();
    }
    Ok(true)
}

fn detect() -> oneshot::Receiver<bool> {
    let (sender, receiver) = oneshot::channel();
    tokio::spawn(async move {
        let installed = match crate::chrome::extension_installed().await {
            Ok(installed) => installed,
            Err(message) => {
                crate::skills::debug_log_at("ERROR", &message);
                false
            }
        };
        let _ = sender.send(installed);
    });
    receiver
}

async fn show(gate: &mut Gate) -> Result<Option<bool>> {
    let _block = crate::bg_rv::StartupDialogBlock::mark();
    let mut terminal = super::setup_terminal()?;
    let mut cleanup = super::TerminalCleanup(true);
    let answer = gate.run(&mut terminal).await;
    let restored = if matches!(answer, Ok(None) | Err(_)) {
        super::restore_terminal_on_exit(&mut terminal)
    } else {
        let _ = terminal.show_cursor();
        super::restore_terminal()
    };
    cleanup.0 = false;
    if !restored {
        anyhow::bail!("Could not restore terminal keyboard modes");
    }
    answer
}

enum Kind {
    Notice {
        installed: bool,
        detecting: Option<oneshot::Receiver<bool>>,
    },
    Offer {
        mode: Mode,
        choice: usize,
        opened: Instant,
        refused: Option<Instant>,
        held_since: Instant,
        settled: bool,
    },
}

struct Gate {
    kind: Kind,
    theme: String,
    color_level: u8,
    selected: Color,
    hint: Color,
    hint_mod: Modifier,
    presses: ExitPresses,
}

impl Gate {
    fn new(kind: Kind) -> Gate {
        let theme = gate_theme();
        let color_level = if matches!(theme.as_str(), "auto" | "dark" | "light") {
            crate::daemon_client::claude_color_level(std::io::stdout().is_terminal())
        } else {
            0
        };
        let (_, selected, hint, hint_mod) = screen_gate_palette(&theme, true, color_level);
        Gate { kind, theme, color_level, selected, hint, hint_mod, presses: ExitPresses::default() }
    }

    async fn run(&mut self, terminal: &mut Term) -> Result<Option<bool>> {
        let auto_theme = self.theme == "auto";
        let mut theme_watch = crate::system_theme::Watch::default();
        theme_watch.follow(auto_theme);
        loop {
            if auto_theme {
                (_, self.selected, self.hint, self.hint_mod) = screen_gate_palette(&self.theme, true, self.color_level);
            }
            let now = Instant::now();
            self.presses.expire(now);
            match &mut self.kind {
                Kind::Notice { installed, detecting } => {
                    if let Some(found) = detecting.as_mut().and_then(|receiver| receiver.try_recv().ok()) {
                        *installed = found;
                        *detecting = None;
                    }
                }
                Kind::Offer { choice, held_since, settled, .. } => {
                    if !*settled && now.duration_since(*held_since) >= REFUSE_WINDOW {
                        *settled = true;
                        *choice = 0;
                    }
                }
            }
            terminal.draw(|frame| self.draw(frame))?;
            if event::poll(Duration::from_millis(40))? {
                let event = event::read()?;
                theme_watch.handle(&event);
                if let Event::Key(key) = event {
                    if key.kind == KeyEventKind::Press || key.kind == KeyEventKind::Repeat {
                        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                        let meta = key.modifiers.contains(KeyModifiers::ALT);
                        let exit_key = match key.code {
                            KeyCode::Char('c' | 'C') if ctrl => Some(0),
                            KeyCode::Char('d' | 'D') if ctrl => Some(1),
                            _ => None,
                        };
                        if let Some(index) = exit_key {
                            if self.presses.press(index, Instant::now()) {
                                return Ok(None);
                            }
                        } else if let Some(answer) = self.key(key.code, ctrl || meta) {
                            return Ok(Some(answer));
                        }
                    }
                }
            }
            tokio::task::yield_now().await;
        }
    }

    fn key(&mut self, code: KeyCode, modified: bool) -> Option<bool> {
        match &mut self.kind {
            Kind::Notice { .. } => (code == KeyCode::Esc || (code == KeyCode::Enter && !modified)).then_some(false),
            Kind::Offer { choice, .. } => match code {
                KeyCode::Up | KeyCode::Char('k') => {
                    *choice = 0;
                    None
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    *choice = 1;
                    None
                }
                KeyCode::Enter => {
                    let accepted = *choice == 1;
                    self.decide(accepted)
                }
                KeyCode::Esc => self.decide(false),
                _ => None,
            },
        }
    }

    fn decide(&mut self, accepted: bool) -> Option<bool> {
        let Kind::Offer { opened, refused, held_since, settled, .. } = &mut self.kind else { return None };
        let now = Instant::now();
        if now.duration_since(*opened) < REFUSE_WINDOW || refused.is_some_and(|at| now.duration_since(at) < REFUSE_WINDOW) {
            *refused = Some(now);
            *held_since = now;
            *settled = false;
            return None;
        }
        crate::chrome::record_offer(accepted);
        Some(accepted)
    }

    fn chrome_yellow(&self) -> Color {
        match crate::system_theme::resolve(&self.theme) {
            "light-ansi" => super::markdown::ansi_color("yellow"),
            "dark-ansi" => super::markdown::ansi_color("yellowBright"),
            _ if self.color_level >= 3 && matches!(self.theme.as_str(), "auto" | "dark" | "light") => Color::Rgb(251, 188, 4),
            _ => super::markdown::color(251, 188, 4),
        }
    }

    fn draw(&self, frame: &mut Frame) {
        let area = frame.area();
        let width = area.width as usize;
        let inner = width.saturating_sub(4).max(1);
        let dim = Style::default().fg(self.hint);
        let mut paragraphs: Vec<Vec<(String, Style)>> = Vec::new();
        let (title, accent, guide) = match &self.kind {
            Kind::Notice { installed, .. } => {
                let accent = self.chrome_yellow();
                let mut about = vec![(ABOUT.to_string(), Style::default())];
                if !installed {
                    about.push((format!("\n\n{REQUIRES} "), Style::default()));
                    about.push((crate::chrome::INSTALL_URL.to_string(), link(crate::chrome::INSTALL_URL)));
                }
                paragraphs.push(about);
                paragraphs.push(vec![(ASKS_FIRST.to_string(), dim)]);
                paragraphs.push(vec![
                    ("For more info, use ".into(), dim),
                    ("/chrome".into(), dim.fg(accent).add_modifier(Modifier::BOLD)),
                    (" or visit ".into(), dim),
                    (DOCS_URL.to_string(), link(DOCS_URL).patch(dim)),
                ]);
                let guide = crate::keybindings::byline(&[
                    crate::keybindings::key_hint("enter", "continue"),
                    crate::keybindings::hint("confirm:no", "Confirmation", "Esc", "close"),
                ]);
                (NOTICE_TITLE, accent, guide)
            }
            Kind::Offer { mode, .. } => {
                let note = match mode {
                    Mode::DontAsk => DONT_ASK_NOTE,
                    Mode::Auto => AUTO_NOTE,
                    _ => PROMPT_NOTE,
                };
                paragraphs.push(vec![(OFFER_BODY.to_string(), Style::default())]);
                paragraphs.push(vec![
                    (format!("{note} {TURN_OFF} "), dim),
                    ("/chrome".into(), dim.fg(self.selected).add_modifier(Modifier::BOLD)),
                    (".".into(), dim),
                ]);
                let guide = crate::keybindings::byline(&[
                    crate::keybindings::key_hint("enter", "confirm"),
                    crate::keybindings::hint("confirm:no", "Confirmation", "Esc", "keep browser tools off"),
                ]);
                (OFFER_TITLE, self.selected, guide)
            }
        };
        let mut lines: Vec<Line<'static>> = vec![
            Line::from(""),
            Line::from(Span::styled("\u{2500}".repeat(width), Style::default().fg(accent))),
            Line::from(vec![Span::raw("  "), Span::styled(title, Style::default().fg(accent).add_modifier(Modifier::BOLD))]),
        ];
        for paragraph in &paragraphs {
            lines.push(Line::from(""));
            wrapped(&mut lines, paragraph, inner);
        }
        if let Kind::Offer { choice, .. } = &self.kind {
            lines.push(Line::from(""));
            for (index, label) in OFFER_OPTIONS.iter().enumerate() {
                if index == *choice {
                    lines.push(Line::from(vec![
                        Span::raw("  "),
                        Span::styled("\u{276f}", Style::default().fg(self.selected)),
                        Span::raw(" "),
                        Span::styled(*label, Style::default().fg(self.selected)),
                    ]));
                } else {
                    lines.push(Line::from(format!("    {label}")));
                }
            }
        }
        let guide = match self.presses.notice {
            Some(key) => format!("Press {key} again to exit"),
            None => guide,
        };
        lines.push(Line::from(""));
        lines.push(Line::from(vec![Span::raw("  "), Span::styled(guide, Style::default().fg(self.hint).add_modifier(self.hint_mod))]));
        frame.render_widget(Paragraph::new(lines), area);
    }
}

fn link(url: &str) -> Style {
    crate::ansi::register_link(url).map(crate::ansi::link_style).unwrap_or_default()
}

pub(super) fn wrapped(out: &mut Vec<Line<'static>>, runs: &[(String, Style)], width: usize) {
    let styles: Vec<Style> = runs.iter().flat_map(|(text, style)| text.chars().map(move |_| *style)).collect();
    let text: String = runs.iter().map(|(text, _)| text.as_str()).collect();
    let mut at = 0;
    for line in text.split('\n') {
        let rows = wrap(line, width);
        if rows.is_empty() {
            out.push(Line::from(""));
        }
        for row in rows {
            let mut spans = vec![Span::raw("  ")];
            for ch in row.chars() {
                let style = styles[at];
                at += 1;
                let joins = spans.len() > 1 && spans.last().is_some_and(|last| last.style == style);
                match spans.last_mut() {
                    Some(last) if joins => last.content.to_mut().push(ch),
                    _ => spans.push(Span::styled(ch.to_string(), style)),
                }
            }
            out.push(Line::from(spans));
        }
        at += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    fn screen(kind: Kind) -> String {
        let gate = Gate::new(kind);
        let mut terminal = Terminal::new(TestBackend::new(240, 30)).expect("a test terminal");
        terminal.draw(|frame| gate.draw(frame)).expect("a frame");
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| (0..buffer.area.width).map(|x| buffer[(x, y)].symbol()).collect::<String>().trim_end().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn offer(mode: Mode) -> Kind {
        let now = Instant::now();
        Kind::Offer { mode, choice: 0, opened: now, refused: None, held_since: now, settled: false }
    }

    #[test]
    fn the_offer_names_who_answers_browser_actions_in_this_mode() {
        for (mode, note) in [(Mode::DontAsk, DONT_ASK_NOTE), (Mode::Auto, AUTO_NOTE), (Mode::Default, PROMPT_NOTE), (Mode::Plan, PROMPT_NOTE)] {
            let text = screen(offer(mode));
            assert!(text.contains(&format!("{note} {TURN_OFF} /chrome.")), "{mode:?}: {text}");
            for other in [DONT_ASK_NOTE, AUTO_NOTE, PROMPT_NOTE].into_iter().filter(|other| *other != note) {
                assert!(!text.contains(other), "{mode:?}");
            }
        }
        let notice = screen(Kind::Notice { installed: true, detecting: None });
        assert!(notice.contains(ASKS_FIRST), "{notice}");
    }
}
