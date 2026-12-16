use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::{App, QueuedInput, UiItem};
use crate::session_owner::ask::{self, Check, CopyPlan, Question, Remember};
use crate::tui::markdown::Theme;

const ESC_GRACE: Duration = Duration::from_millis(250);
const CONFIRM_ARM: Duration = Duration::from_millis(500);

const KEPT: &str = "This session has held a conversation from an organization whose policy disables using it outside that organization, so it can\u{2019}t be copied.";
const KEY_BACK: &str = "To go back, exit, turn the API key on or off (shell, settings, or /config in a new session), then resume.";
const SHARES: &str = "Continuing this conversation in a new account shares its history, including the files that Claude read, with that account.";
const UNATTENDED: &str = " From then on, this conversation's loops and scheduled tasks can run, and remote control, if it's on, can upload the history, even if you type nothing.";
const ADMINS: &str = " Its organization's admins may be able to read it.";
const UNSAVED: &str = "That choice may not be saved, so you may be asked again.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Choice {
    Exit,
    Login,
    Copy,
    Remember,
}

struct Confirm {
    choice: Choice,
    go_back: bool,
    opened: Instant,
}

pub(super) struct AccountAsk {
    question: Question,
    sel: usize,
    opened: Instant,
    confirm: Option<Confirm>,
    login: bool,
}

enum Key {
    Pass,
    Taken,
    Choose(Choice),
    Act(Choice),
}

impl AccountAsk {
    pub(super) fn new(question: Question, now: Instant) -> AccountAsk {
        AccountAsk { question, sel: 0, opened: now, confirm: None, login: false }
    }

    fn options(&self) -> Vec<(String, Choice)> {
        let question = &self.question;
        let mut options = vec![("Exit Claude Code".to_string(), Choice::Exit)];
        if question.can_change_login {
            options.push(("Change login".to_string(), Choice::Login));
        }
        if question.can_copy && !question.kept {
            options.push((format!("Copy to {} and continue", question.now), Choice::Copy));
        }
        if question.can_remember {
            let started = question.started.as_deref().unwrap_or_default();
            options.push((format!("Continue, and don't ask again for {started} \u{2192} {}", question.now), Choice::Remember));
        }
        options
    }

    fn shown(&self) -> bool {
        !self.login
    }

    fn key(&mut self, key: &KeyEvent, now: Instant) -> Key {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && matches!(key.code, KeyCode::Char('c' | 'd' | 'C' | 'D')) {
            return Key::Pass;
        }
        let action = crate::keybindings::action(key, &["Select"]);
        let action = action.as_deref();
        if let Some(confirm) = self.confirm.as_mut() {
            match key.code {
                _ if action == Some("select:previous") => confirm.go_back = false,
                _ if action == Some("select:next") => confirm.go_back = true,
                _ if action == Some("select:cancel") => self.confirm = None,
                _ if action == Some("select:accept") => {
                    if now.saturating_duration_since(confirm.opened) < CONFIRM_ARM {
                        return Key::Taken;
                    }
                    if confirm.go_back {
                        self.confirm = None;
                    } else {
                        return Key::Act(confirm.choice);
                    }
                }
                _ => {}
            }
            return Key::Taken;
        }
        let count = self.options().len();
        match key.code {
            _ if action == Some("select:previous") => self.sel = self.sel.saturating_sub(1),
            _ if action == Some("select:next") => self.sel = (self.sel + 1).min(count.saturating_sub(1)),
            _ if action == Some("select:cancel") => {
                if now.saturating_duration_since(self.opened) >= ESC_GRACE {
                    return Key::Choose(Choice::Exit);
                }
            }
            _ if action == Some("select:accept") => {
                let choice = self.options().get(self.sel).map_or(Choice::Exit, |(_, choice)| *choice);
                return Key::Choose(choice);
            }
            KeyCode::Home | KeyCode::End | KeyCode::PageUp | KeyCode::PageDown => self.sel = 0,
            _ => {}
        }
        Key::Taken
    }

    pub(super) fn lines(&self, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let room = width.saturating_sub(4).max(1);
        let warning = Style::default().fg(theme.warning);
        let dim = theme.dim_style();
        let accent = Style::default().fg(theme.suggestion);
        let question = &self.question;
        let wrapped = |text: &str, style: Style| -> Vec<Line<'static>> {
            crate::tui::panel::wrap_under(text, room).into_iter().map(|row| Line::from(vec![Span::raw("  "), Span::styled(row, style)])).collect()
        };
        let mut out = vec![Line::from(Span::styled("\u{2500}".repeat(width.max(1)), warning))];
        let mut blocks: Vec<Vec<Line<'static>>> = Vec::new();
        let (title, rows, guide) = match &self.confirm {
            Some(confirm) => {
                let title = match confirm.choice {
                    Choice::Copy => format!("Copy this session to {}?", question.now),
                    _ => format!("Continue this session as {}?", question.now),
                };
                let mut text = SHARES.to_string();
                if question.note.is_some() && confirm.choice == Choice::Copy {
                    text.push_str(UNATTENDED);
                }
                if !crate::tools::remote_trigger::claude_ai_subscriber() || !consumer_plan() {
                    text.push_str(ADMINS);
                }
                if confirm.choice == Choice::Remember {
                    text.push_str(&format!(
                        " You won't be asked again about sessions started as {} while you're logged in as {}.",
                        question.started.as_deref().unwrap_or_default(),
                        question.now
                    ));
                }
                blocks.push(wrapped(&text, Style::default()));
                let labels = [("Continue", !confirm.go_back), ("Go Back", confirm.go_back)];
                (title, labels.iter().map(|(label, focused)| option_row(label, *focused, accent)).collect::<Vec<_>>(), crate::keybindings::confirm_guide())
            }
            None => {
                let title = format!("This session belongs to another {}", question.differs_by);
                let using = if question.can_change_login { "Logged in as  " } else { "Using         " };
                blocks.push(vec![
                    Line::from(vec![Span::raw("  "), Span::styled("Started as    ", dim), Span::raw(question.started.clone().unwrap_or_else(|| "another account".into()))]),
                    Line::from(vec![Span::raw("  "), Span::styled(using, dim), Span::raw(question.now.clone())]),
                ]);
                if let Some(note) = &question.note {
                    blocks.push(wrapped(note, Style::default()));
                }
                if question.note.is_none() && !question.can_change_login {
                    blocks.push(wrapped(KEY_BACK, Style::default()));
                }
                if question.kept {
                    blocks.push(wrapped(KEPT, Style::default()));
                }
                let rows = self.options().iter().enumerate().map(|(index, (label, _))| option_row(label, index == self.sel, accent)).collect();
                let guide = crate::keybindings::byline(&[
                    crate::keybindings::key_hint("enter", "confirm"),
                    crate::keybindings::hint("confirm:no", "Confirmation", "Esc", "exit"),
                ]);
                (title, rows, guide)
            }
        };
        out.extend(wrapped(&title, warning.add_modifier(Modifier::BOLD)));
        blocks.push(rows);
        for block in blocks {
            out.push(Line::default());
            out.extend(block);
        }
        out.push(Line::default());
        out.push(Line::from(vec![Span::raw("  "), Span::styled(guide, dim.add_modifier(Modifier::ITALIC))]));
        out
    }
}

fn consumer_plan() -> bool {
    crate::oauth::load().and_then(|stored| stored.subscription_type).is_some_and(|plan| matches!(plan.as_str(), "max" | "pro"))
}

fn option_row(label: &str, focused: bool, accent: Style) -> Line<'static> {
    Line::from(vec![
        Span::raw("  "),
        Span::styled(if focused { "\u{276f}" } else { " " }, if focused { accent } else { Style::default() }),
        Span::raw(" "),
        Span::styled(label.to_string(), if focused { accent } else { Style::default() }),
    ])
}

impl App {
    fn owner_path(&self) -> PathBuf {
        crate::config::project_dir(&self.cwd).join(format!("{}.jsonl", self.session_id))
    }

    fn record_owner_row(&mut self, row: Option<serde_json::Value>) {
        let Some(row) = row else { return };
        if let Ok(mut guard) = self.rt.session.lock() {
            if let Some(session) = guard.as_mut() {
                session.record_session_owner(row);
            }
        }
    }

    fn owner_check(&mut self) -> Option<Option<bool>> {
        if self.remote_attached() {
            return None;
        }
        let asked = ask::check(&self.session_id, &self.owner_path());
        self.record_owner_row(asked.owner_row);
        match asked.check {
            Check::Clear => {
                if self.account_ask.take().is_some() {
                    self.repin();
                }
                None
            }
            Check::StillOpen => Some(None),
            Check::Open(question) => {
                let signed_in = question.signed_in;
                self.account_ask = Some(AccountAsk::new(question, Instant::now()));
                self.repin();
                Some(Some(signed_in))
            }
        }
    }

    pub(super) fn ask_about_session_owner(&mut self) -> bool {
        self.owner_check().is_some()
    }

    pub(super) fn account_ask_shown(&self) -> bool {
        self.account_ask.as_ref().is_some_and(AccountAsk::shown)
    }

    pub(super) fn account_ask_lines(&self, width: usize) -> Option<Vec<Line<'static>>> {
        self.account_ask.as_ref().filter(|dialog| dialog.shown()).map(|dialog| dialog.lines(width, &self.theme))
    }

    pub(super) fn account_ask_key(&mut self, key: KeyEvent) -> bool {
        let Some(dialog) = self.account_ask.as_mut().filter(|dialog| dialog.shown()) else { return false };
        let outcome = dialog.key(&key, Instant::now());
        match outcome {
            Key::Pass => return false,
            Key::Taken => {}
            Key::Choose(choice @ (Choice::Copy | Choice::Remember)) => {
                dialog.confirm = Some(Confirm { choice, go_back: true, opened: Instant::now() });
            }
            Key::Choose(choice) | Key::Act(choice) => self.account_act(choice),
        }
        self.repin();
        true
    }

    fn account_act(&mut self, choice: Choice) {
        if choice != Choice::Exit {
            let _ = self.rt.api.reload_credential();
            match self.owner_check() {
                None => return,
                Some(Some(signed_in)) if signed_in || choice != Choice::Login => return,
                Some(_) => {}
            }
        }
        let started = self.account_ask.as_ref().and_then(|dialog| dialog.question.started.clone());
        match choice {
            Choice::Exit => {
                self.keep_queue_in_history();
                self.account_ask = None;
                self.request_exit();
            }
            Choice::Login if crate::commands::login_command_enabled() => {
                if let Some(dialog) = self.account_ask.as_mut() {
                    dialog.login = true;
                    dialog.confirm = None;
                }
                super::login_dialog::open(self);
            }
            Choice::Login => {}
            Choice::Remember => match ask::remember(&self.session_id, &self.owner_path(), started.as_deref()) {
                Remember::Nothing => {}
                Remember::Saved { now } => {
                    self.account_ask = None;
                    if !self.ask_about_session_owner() {
                        let started = started.unwrap_or_default();
                        self.push_notice(format!("Continued as {now}. You won't be asked again about sessions started as {started} while you're logged in as {now}."));
                    }
                }
                Remember::Unsaved => {
                    crate::skills::debug_log_at("ERROR", "Could not save the account dialog's \"don't ask again\" choice");
                    self.account_ask = None;
                    self.ask_about_session_owner();
                    self.items.push(UiItem::Warning(UNSAVED.into()));
                }
                Remember::Skipped => {
                    self.account_ask = None;
                    self.ask_about_session_owner();
                }
            },
            Choice::Copy => match ask::plan_copy(&self.session_id, &self.owner_path()) {
                CopyPlan::Nothing => {}
                CopyPlan::Recheck => {
                    self.account_ask = None;
                    self.ask_about_session_owner();
                }
                CopyPlan::Into { owner, now } => {
                    if self.rt.session_persistence {
                        if let Err(text) = self.branch_now("") {
                            self.items.push(UiItem::Warning(text));
                            return;
                        }
                    }
                    let row = crate::session_owner::adopt(&self.session_id, &self.owner_path(), owner);
                    self.record_owner_row(row);
                    ask::copied();
                    self.account_ask = None;
                    let original = started.unwrap_or_else(|| "the account that started it".into());
                    self.push_notice(format!("Copied to {now}. The original stays with {original}."));
                }
            },
        }
    }

    fn keep_queue_in_history(&mut self) {
        let typed: Vec<_> = self
            .context_queue
            .iter()
            .filter_map(|queued| match queued {
                QueuedInput::Local(raw, _, input) => Some((raw.clone(), input.clone())),
                _ => None,
            })
            .collect();
        for (raw, input) in typed {
            match input {
                Some(input) => self.remember_input_state(&input),
                None => self.remember_input(&raw),
            }
        }
    }

    pub(super) fn service_account_ask(&mut self) {
        let finished = self.account_ask.as_ref().is_some_and(|dialog| dialog.login) && !self.login.active();
        if !finished {
            return;
        }
        if let Some(dialog) = self.account_ask.as_mut() {
            dialog.login = false;
        }
        if ask::has_sign_in(&self.session_id, &self.owner_path()) {
            ask::release();
            self.account_ask = None;
            self.ask_about_session_owner();
        }
        self.repin();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: &[Line<'static>]) -> Vec<String> {
        lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect()
    }

    fn question() -> Question {
        Question {
            started: Some("a@example.com (Acme)".into()),
            now: "b@example.com (Beta)".into(),
            differs_by: "account",
            can_change_login: true,
            can_copy: true,
            can_remember: true,
            note: None,
            kept: false,
            signed_in: true,
        }
    }

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn the_question_names_both_sign_ins_and_offers_every_allowed_way_on() {
        let dialog = AccountAsk::new(question(), Instant::now());
        let rows = text(&dialog.lines(120, &Theme::default()));
        assert_eq!(rows[1], "  This session belongs to another account");
        assert_eq!(rows[3], "  Started as    a@example.com (Acme)");
        assert_eq!(rows[4], "  Logged in as  b@example.com (Beta)");
        assert_eq!(rows[6], "  \u{276f} Exit Claude Code");
        assert_eq!(rows[7], "    Change login");
        assert_eq!(rows[8], "    Copy to b@example.com (Beta) and continue");
        assert_eq!(rows[9], "    Continue, and don't ask again for a@example.com (Acme) \u{2192} b@example.com (Beta)");
    }

    #[test]
    fn an_api_key_sign_in_says_how_to_go_back_and_a_kept_session_cannot_be_copied() {
        let dialog = AccountAsk::new(Question { can_change_login: false, can_remember: false, kept: true, ..question() }, Instant::now());
        let rows = text(&dialog.lines(400, &Theme::default()));
        assert_eq!(rows[4], "  Using         b@example.com (Beta)");
        assert!(rows.contains(&format!("  {KEY_BACK}")));
        assert!(rows.contains(&format!("  {KEPT}")));
        assert_eq!(dialog.options().iter().map(|(_, choice)| *choice).collect::<Vec<_>>(), [Choice::Exit]);
    }

    #[test]
    fn escape_waits_out_the_grace_then_exits_and_enter_takes_the_focused_row() {
        let opened = Instant::now();
        let mut dialog = AccountAsk::new(question(), opened);
        assert!(matches!(dialog.key(&press(KeyCode::Esc), opened), Key::Taken));
        assert!(matches!(dialog.key(&press(KeyCode::Esc), opened + ESC_GRACE), Key::Choose(Choice::Exit)));
        dialog.key(&press(KeyCode::Down), opened);
        dialog.key(&press(KeyCode::Down), opened);
        assert!(matches!(dialog.key(&press(KeyCode::Enter), opened), Key::Choose(Choice::Copy)));
        dialog.key(&press(KeyCode::End), opened);
        assert!(matches!(dialog.key(&press(KeyCode::Enter), opened), Key::Choose(Choice::Exit)));
        assert!(matches!(dialog.key(&KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL), opened), Key::Pass));
    }

    #[test]
    fn the_confirmation_starts_on_go_back_and_arms_after_a_moment() {
        let opened = Instant::now();
        let mut dialog = AccountAsk::new(question(), opened);
        dialog.confirm = Some(Confirm { choice: Choice::Copy, go_back: true, opened });
        let rows = text(&dialog.lines(400, &Theme::default()));
        assert_eq!(rows[1], "  Copy this session to b@example.com (Beta)?");
        assert!(rows.contains(&"    Continue".to_string()));
        assert!(rows.contains(&"  \u{276f} Go Back".to_string()));
        dialog.key(&press(KeyCode::Up), opened);
        assert!(matches!(dialog.key(&press(KeyCode::Enter), opened), Key::Taken), "not armed yet");
        assert!(matches!(dialog.key(&press(KeyCode::Enter), opened + CONFIRM_ARM), Key::Act(Choice::Copy)));
        assert!(matches!(dialog.key(&press(KeyCode::Esc), opened), Key::Taken));
        assert!(dialog.confirm.is_none(), "Esc goes back");
    }
}
