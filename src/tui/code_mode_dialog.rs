use std::io::IsTerminal;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::backend::CrosstermBackend;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::{Frame, Terminal};

use crate::code_mode::{self, text, Step};
use crate::onboarding::{gate_theme, screen_gate_palette, ExitPresses};

type Term = Terminal<CrosstermBackend<crate::ansi::AnsiStdout>>;

const RESTART_SHOWN: Duration = Duration::from_millis(250);

pub(super) async fn setup_screen(session_id: &str) -> Result<Option<()>> {
    let mut step = code_mode::review_in_setup(session_id).await;
    if step == Step::None {
        return Ok(Some(()));
    }
    let mut gate = Gate::new(step);
    loop {
        let _block = crate::bg_rv::StartupDialogBlock::mark();
        let mut terminal = super::setup_terminal()?;
        let mut cleanup = super::TerminalCleanup(true);
        let answer = gate.run(&mut terminal, session_id).await;
        let restored = if matches!(answer, Ok(Answer::Left) | Err(_)) {
            super::restore_terminal_on_exit(&mut terminal)
        } else {
            let _ = terminal.show_cursor();
            super::restore_terminal()
        };
        cleanup.0 = false;
        if !restored {
            anyhow::bail!("Could not restore terminal keyboard modes");
        }
        match answer? {
            Answer::Left => return Ok(None),
            Answer::Continue => return Ok(Some(())),
            Answer::Restart => super::login_dialog::relaunch(),
            Answer::Step(next) => {
                step = next;
                gate = Gate::new(step);
            }
        }
    }
}

enum Answer {
    Continue,
    Left,
    Restart,
    Step(Step),
}

struct Gate {
    step: Step,
    plain: bool,
    choice: usize,
    theme: String,
    color_level: u8,
    warning: Color,
    dim: Style,
    selected: Color,
    presses: ExitPresses,
}

impl Gate {
    fn new(step: Step) -> Gate {
        let theme = gate_theme();
        let color_level = crate::daemon_client::claude_color_level(std::io::stdout().is_terminal());
        let plain = color_level == 0;
        let mut gate = Gate { step, plain, choice: 0, theme, color_level, warning: Color::Reset, dim: Style::default(), selected: Color::Reset, presses: ExitPresses::default() };
        gate.paint();
        gate
    }

    fn paint(&mut self) {
        let (_, selected, _, _) = screen_gate_palette(&self.theme, true, self.color_level);
        self.selected = selected;
        let theme = super::markdown::Theme::for_name_with_color_level(crate::system_theme::resolve(&self.theme), self.color_level);
        self.warning = theme.warning;
        self.dim = theme.dim_style();
    }

    async fn run(&mut self, terminal: &mut Term, session_id: &str) -> Result<Answer> {
        let answer = self.ask(terminal, session_id).await;
        let _ = terminal.clear();
        answer
    }

    async fn ask(&mut self, terminal: &mut Term, session_id: &str) -> Result<Answer> {
        let auto_theme = self.theme == "auto";
        let mut theme_watch = crate::system_theme::Watch::default();
        theme_watch.follow(auto_theme);
        let opened = Instant::now();
        loop {
            if auto_theme {
                self.paint();
            }
            self.presses.expire(Instant::now());
            terminal.draw(|frame| self.draw(frame))?;
            if self.step != Step::Ask {
                if opened.elapsed() >= RESTART_SHOWN {
                    return Ok(Answer::Restart);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
                continue;
            }
            if event::poll(Duration::from_millis(40))? {
                let event = event::read()?;
                theme_watch.handle(&event);
                if let Event::Key(key) = event {
                    if key.kind == KeyEventKind::Press || key.kind == KeyEventKind::Repeat {
                        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                        let exit_key = match key.code {
                            KeyCode::Char('c' | 'C') if ctrl => Some(0),
                            KeyCode::Char('d' | 'D') if ctrl => Some(1),
                            _ => None,
                        };
                        if let Some(index) = exit_key {
                            if self.presses.press(index, Instant::now()) {
                                return Ok(Answer::Left);
                            }
                            continue;
                        }
                        let decided = match key.code {
                            // The list wraps: with two options either arrow moves to the other.
                            KeyCode::Up | KeyCode::Down => {
                                self.choice = 1 - self.choice;
                                None
                            }
                            KeyCode::Enter if !key.modifiers.contains(KeyModifiers::ALT) => Some(self.choice == 1),
                            KeyCode::Esc => Some(false),
                            _ => None,
                        };
                        if let Some(accepted) = decided {
                            return Ok(match code_mode::answer_dialog(accepted, session_id).await {
                                Step::None => Answer::Continue,
                                next => Answer::Step(next),
                            });
                        }
                    }
                }
            }
            tokio::task::yield_now().await;
        }
    }

    fn draw(&self, frame: &mut Frame) {
        let area = frame.area();
        if self.step != Step::Ask {
            frame.render_widget(Paragraph::new(vec![Line::from(Span::styled(text::restarting(self.step.name()), if self.plain { Style::default() } else { self.dim }))]), area);
            return;
        }
        let width = area.width as usize;
        let inner = width.saturating_sub(4).max(1);
        let accent = self.warning;
        let plain = Style::default();
        let bare = self.plain;
        let styled = |style: Style| if bare { Style::default() } else { style };
        let mut lines: Vec<Line<'static>> = vec![
            Line::from(""),
            Line::from(Span::styled("\u{2500}".repeat(width), styled(Style::default().fg(accent)))),
            Line::from(vec![Span::raw("  "), Span::styled(text::DIALOG_TITLE, styled(Style::default().fg(accent).add_modifier(Modifier::BOLD)))]),
        ];
        for (index, paragraph) in text::dialog_paragraphs().into_iter().enumerate() {
            lines.push(Line::from(""));
            let style = if index == 2 { styled(plain.add_modifier(Modifier::BOLD)) } else { plain };
            super::chrome_offer::wrapped(&mut lines, &[(paragraph, style)], inner);
        }
        lines.push(Line::from(""));
        for (index, label) in text::dialog_options().into_iter().enumerate() {
            if index == self.choice {
                lines.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled("\u{276f}", styled(Style::default().fg(self.selected))),
                    Span::raw(" "),
                    Span::styled(label, styled(Style::default().fg(self.selected))),
                ]));
            } else {
                lines.push(Line::from(format!("    {label}")));
            }
        }
        lines.push(Line::from(""));
        lines.push(Line::from(vec![Span::raw("  "), Span::styled(text::DIALOG_FOOTER, styled(self.dim))]));
        let guide = match self.presses.notice {
            Some(key) => format!("Press {key} again to exit"),
            None => crate::keybindings::byline(&[
                crate::keybindings::key_hint("enter", "confirm"),
                crate::keybindings::hint("confirm:no", "Confirmation", "Esc", "start without it"),
            ]),
        };
        lines.push(Line::from(""));
        lines.push(Line::from(vec![Span::raw("  "), Span::styled(guide, styled(self.dim))]));
        frame.render_widget(Paragraph::new(lines), area);
    }
}
