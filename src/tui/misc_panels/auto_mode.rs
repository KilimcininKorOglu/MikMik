use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use bun_width::StringWidth;

use super::{guide, head, wrap, wrap_ansi, MiscPanel};
use crate::tui::dialog_guide::Escape;
use crate::auto_mode_setup::{self as setup, Answers, Mode, Posture, Proposal, Saved};
use crate::tui::markdown::Theme;
use crate::tui::{App, UiItem};

const FRESH: Duration = Duration::from_millis(250);

const TITLE: &str = "Teach auto mode about your environment?";
const DESCRIPTION: &str = "Claude Code reads this project, your recent Claude sessions, and optionally your shell history and other repositories. Claude analyzes this data and customizes auto mode to make better decisions.";
const POSTURE_LABEL: &str = "How you use Claude here";
const SHELL_LABEL: &str = "Also scan shell history";
const REPOS_LABEL: &str = "Also scan your other repos";
const CONTINUE_LABEL: &str = "Continue";
const EXISTING_TITLE: &str = "You already have auto-mode entries \u{2014} add to them, or start fresh?";
const EXISTING_OPTIONS: [&str; 3] = ["Add to them (keeps your existing entries)", "Start fresh (replaces the environment section)", "Cancel"];
const REVIEW_OPTIONS: [&str; 2] = ["Looks good \u{2014} save it", "Discard and exit"];
const FLAGGED_OPTIONS: [&str; 3] = ["Remove them all", "Pick which to remove", "Leave them"];

pub(super) const ARGS: &str = "/auto-mode-setup doesn\u{2019}t take arguments \u{2014} run it on its own to open the setup dialog. In non-interactive mode, use --propose / --apply-file.";
const RUNNING: &str = "An auto-mode setup is already in progress \u{2014} the proposal review will pop up when the scan finishes. (The scan shows in the background tasks list.)";
const WRAPPING_UP: &str = "An auto-mode setup is already wrapping up \u{2014} if its proposal review hasn\u{2019}t popped up, answer it when it does; if you just stopped the scan, it\u{2019}s winding down \u{2014} try again in a moment.";
const STARTED: &str = "Gathering data and drafting your auto-mode setup; back soon";
const DISCARDED: &str = "Auto-mode proposal discarded \u{2014} nothing was saved. Re-run /auto-mode-setup anytime.";

enum Run {
    Scanning { mode: Mode, handle: tokio::task::JoinHandle<Result<Proposal, setup::Failure>> },
    Review { mode: Mode, proposal: Proposal },
    Flagged { saved: Saved, flagged: Vec<String> },
    Asking,
}

static RUN: Mutex<Option<Run>> = Mutex::new(None);

#[derive(Clone, Copy, PartialEq)]
enum Field {
    Posture,
    Shell,
    Repos,
    Continue,
}

const FIELDS: [Field; 4] = [Field::Posture, Field::Shell, Field::Repos, Field::Continue];

enum Step {
    Existing { focus: usize },
    Confirm { focus: usize },
    Review { proposal: Proposal, mode: Mode, focus: usize },
    Flagged { saved: Saved, flagged: Vec<String>, focus: usize },
    Pick { saved: Saved, flagged: Vec<String>, focus: usize, selected: Vec<String> },
}

pub(in crate::tui) struct Dialog {
    step: Step,
    mode: Mode,
    posture: Posture,
    shell: bool,
    repos: bool,
    last_accept: Instant,
}

enum Outcome {
    Stay,
    Cancel,
    Start(Answers),
    Reviewed { accepted: bool },
    Removal { saved: Saved, remove: Vec<String> },
}

impl Dialog {
    fn new(step: Step) -> Dialog {
        Dialog { step, mode: Mode::Append, posture: Posture::Mixed, shell: true, repos: false, last_accept: Instant::now() }
    }

    fn fresh(&mut self) -> bool {
        let now = Instant::now();
        let fresh = now.duration_since(self.last_accept) >= FRESH;
        self.last_accept = now;
        fresh
    }

    fn key(&mut self, key: KeyEvent) -> Outcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let up = matches!(key.code, KeyCode::Up | KeyCode::Char('k')) && !ctrl || (ctrl && key.code == KeyCode::Char('p'));
        let down = matches!(key.code, KeyCode::Down | KeyCode::Char('j')) && !ctrl || (ctrl && key.code == KeyCode::Char('n'));
        let enter = key.code == KeyCode::Enter;
        let space = key.code == KeyCode::Char(' ');
        if key.code == KeyCode::Esc {
            return match self.step {
                Step::Existing { .. } | Step::Confirm { .. } => Outcome::Cancel,
                Step::Review { .. } => Outcome::Reviewed { accepted: false },
                Step::Flagged { .. } | Step::Pick { .. } => self.resolve_flagged(Vec::new()),
            };
        }
        if matches!(self.step, Step::Review { .. } | Step::Flagged { .. }) && !self.fresh_input() {
            return Outcome::Stay;
        }
        match &mut self.step {
            Step::Existing { focus } => {
                if up {
                    *focus = (*focus + 2) % 3;
                } else if down {
                    *focus = (*focus + 1) % 3;
                }
                let chosen = match crate::tui::panel::select_code(key.code) {
                    KeyCode::Enter => Some(*focus),
                    KeyCode::Char(digit @ '1'..='3') if !ctrl => Some(digit as usize - '1' as usize),
                    _ => None,
                };
                let Some(chosen) = chosen else { return Outcome::Stay };
                if !self.fresh() {
                    return Outcome::Stay;
                }
                if chosen == 2 {
                    return Outcome::Cancel;
                }
                self.mode = if chosen == 0 { Mode::Append } else { Mode::Replace };
                self.step = Step::Confirm { focus: 1 };
                self.last_accept = Instant::now();
                Outcome::Stay
            }
            Step::Confirm { focus } => {
                if up {
                    *focus = (*focus + FIELDS.len() - 1) % FIELDS.len();
                    return Outcome::Stay;
                }
                if down {
                    *focus = (*focus + 1) % FIELDS.len();
                    return Outcome::Stay;
                }
                let field = FIELDS[*focus];
                // Enter and Space on the posture row are swallowed rather than
                // cycling it.
                if field == Field::Posture && (enter || space) {
                    self.fresh();
                    return Outcome::Stay;
                }
                let left = key.code == KeyCode::Left;
                let right = key.code == KeyCode::Right;
                if !(enter || space || left || right) {
                    return Outcome::Stay;
                }
                match field {
                    Field::Posture => {
                        let at = Posture::ALL.iter().position(|posture| *posture == self.posture).unwrap_or(0);
                        let count = Posture::ALL.len();
                        self.posture = Posture::ALL[if right { (at + 1) % count } else { (at + count - 1) % count }];
                        Outcome::Stay
                    }
                    Field::Shell | Field::Repos => {
                        if self.fresh() {
                            let flag = if field == Field::Shell { &mut self.shell } else { &mut self.repos };
                            *flag = !*flag;
                        }
                        Outcome::Stay
                    }
                    Field::Continue if enter || space => {
                        if !self.fresh() {
                            return Outcome::Stay;
                        }
                        Outcome::Start(Answers { posture: self.posture, shell_history: self.shell, home_repos: self.repos, all_projects: false })
                    }
                    Field::Continue => Outcome::Stay,
                }
            }
            Step::Review { focus, .. } => {
                if up || down {
                    *focus = 1 - *focus;
                    return Outcome::Stay;
                }
                if !enter {
                    return Outcome::Stay;
                }
                let accepted = *focus == 0;
                self.last_accept = Instant::now();
                Outcome::Reviewed { accepted }
            }
            Step::Flagged { focus, .. } => {
                if up {
                    *focus = (*focus + 2) % 3;
                    return Outcome::Stay;
                }
                if down {
                    *focus = (*focus + 1) % 3;
                    return Outcome::Stay;
                }
                if !enter {
                    return Outcome::Stay;
                }
                let chosen = *focus;
                self.last_accept = Instant::now();
                let Step::Flagged { saved, flagged, .. } = std::mem::replace(&mut self.step, Step::Existing { focus: 0 }) else { return Outcome::Stay };
                match chosen {
                    0 => Outcome::Removal { saved, remove: flagged },
                    1 => {
                        self.step = Step::Pick { saved, flagged, focus: 0, selected: Vec::new() };
                        Outcome::Stay
                    }
                    _ => Outcome::Removal { saved, remove: Vec::new() },
                }
            }
            Step::Pick { flagged, focus, selected, .. } => {
                let submit = flagged.len();
                if up {
                    *focus = focus.saturating_sub(1);
                    return Outcome::Stay;
                }
                if down {
                    *focus = (*focus + 1).min(submit);
                    return Outcome::Stay;
                }
                if !(enter || space || key.code == KeyCode::Char('\u{3000}')) {
                    return Outcome::Stay;
                }
                if *focus < submit {
                    let rule = flagged[*focus].clone();
                    match selected.iter().position(|chosen| *chosen == rule) {
                        Some(at) => {
                            selected.remove(at);
                        }
                        None => selected.push(rule),
                    }
                    return Outcome::Stay;
                }
                if !enter {
                    return Outcome::Stay;
                }
                let chosen = selected.clone();
                self.resolve_flagged(chosen)
            }
        }
    }

    fn fresh_input(&mut self) -> bool {
        let now = Instant::now();
        if now.duration_since(self.last_accept) < FRESH {
            self.last_accept = now;
            return false;
        }
        true
    }

    fn resolve_flagged(&mut self, remove: Vec<String>) -> Outcome {
        match std::mem::replace(&mut self.step, Step::Existing { focus: 0 }) {
            Step::Flagged { saved, .. } | Step::Pick { saved, .. } => Outcome::Removal { saved, remove },
            other => {
                self.step = other;
                Outcome::Stay
            }
        }
    }

    pub(super) fn lines(&self, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let accent = Style::default().fg(theme.suggestion);
        let dim = theme.dim_style();
        let inner = width.saturating_sub(4).max(1);
        let mut out = Vec::new();
        match &self.step {
            Step::Existing { focus } => {
                out.extend(head(width, EXISTING_TITLE, theme.suggestion));
                out.push(Line::default());
                for (index, label) in EXISTING_OPTIONS.iter().enumerate() {
                    out.push(option_row(label, Some(index + 1), index == *focus, accent, dim));
                }
                out.push(Line::default());
                out.push(guide("Enter to continue \u{b7} Esc to cancel", Escape::Cancel, theme));
            }
            Step::Confirm { focus } => {
                out.extend(head(width, TITLE, theme.suggestion));
                out.push(Line::default());
                for row in wrap(DESCRIPTION, inner) {
                    out.push(Line::from(vec![Span::raw("  "), Span::raw(row)]));
                }
                out.push(Line::default());
                let labels = [POSTURE_LABEL, SHELL_LABEL, REPOS_LABEL, CONTINUE_LABEL];
                let column = labels.iter().map(|label| label.width()).max().unwrap_or(0);
                for (index, field) in FIELDS.iter().enumerate() {
                    if *field == Field::Continue {
                        out.push(Line::default());
                    }
                    let focused = index == *focus;
                    let label = labels[index];
                    let mut spans = vec![
                        Span::raw("  "),
                        pointer(focused, accent),
                        Span::raw(" "),
                        Span::styled(label.to_string(), if focused { accent } else { Style::default() }),
                        Span::raw(" ".repeat(column - label.width() + 2)),
                    ];
                    let value_style = if focused { accent } else { Style::default() };
                    match field {
                        Field::Posture if focused => {
                            spans.push(Span::styled("\u{2039} ", dim));
                            spans.push(Span::styled(self.posture.label(), value_style));
                            spans.push(Span::styled(" \u{203a}", dim));
                        }
                        Field::Posture => spans.push(Span::raw(self.posture.label())),
                        Field::Shell => spans.push(Span::styled(self.shell.to_string(), value_style)),
                        Field::Repos => spans.push(Span::styled(self.repos.to_string(), value_style)),
                        Field::Continue => {}
                    }
                    out.push(Line::from(spans));
                }
                out.push(Line::default());
                out.push(guide("\u{2190}/\u{2192} to change \u{b7} Enter to continue \u{b7} Esc to cancel", Escape::Cancel, theme));
            }
            Step::Review { proposal, focus, .. } => {
                out.extend(head(width, "Review proposed auto-mode setup", theme.suggestion));
                let without_defaults = |rules: &[String]| rules.iter().filter(|rule| *rule != setup::DEFAULTS_ENTRY).cloned().collect::<Vec<_>>();
                let sections: [(&str, Vec<String>, Option<&str>, bool, bool); 5] = [
                    ("Environment", proposal.environment.clone(), None, false, true),
                    ("Allow carve-outs", without_defaults(&proposal.allow), Some("none suggested \u{2014} defaults look like they cover your usage"), false, false),
                    ("Extra soft blocks", without_defaults(&proposal.soft_deny), Some("none suggested"), false, false),
                    ("Extra hard blocks", without_defaults(&proposal.hard_deny), Some("none suggested"), false, false),
                    ("Notes", proposal.notes.clone(), Some("none"), true, false),
                ];
                for (label, entries, empty, dimmed, headers) in sections {
                    out.push(Line::default());
                    out.push(Line::from(vec![Span::raw("  "), Span::styled(label.to_string(), Style::default().add_modifier(Modifier::BOLD))]));
                    if entries.is_empty() {
                        text_rows(&mut out, &format!(" {}", empty.unwrap_or("nothing found")), inner, dim);
                        continue;
                    }
                    for entry in entries {
                        let entry = one_line(&entry);
                        match entry.strip_prefix("### ").filter(|_| headers) {
                            Some(heading) => text_rows(&mut out, &format!("  {heading}"), inner, dim),
                            None => text_rows(&mut out, &format!("  \u{b7} {entry}"), inner, if dimmed { dim } else { Style::default() }),
                        }
                    }
                }
                out.push(Line::default());
                for (index, label) in REVIEW_OPTIONS.iter().enumerate() {
                    out.push(option_row(label, None, index == *focus, accent, dim));
                }
                out.push(Line::default());
                out.push(guide("Enter to confirm \u{b7} Esc to cancel", Escape::Cancel, theme));
            }
            Step::Flagged { flagged, focus, .. } => {
                out.extend(head(width, "Review rules that skip checks", theme.suggestion));
                out.push(Line::default());
                text_rows(&mut out, "These permissions.allow entries in your user settings are broad enough that auto mode either ignores them at runtime, or auto-approves destructive commands with no check. Removing one means matching commands prompt again outside auto mode too.", inner, dim);
                out.push(Line::default());
                for rule in flagged {
                    text_rows(&mut out, &format!(" \u{b7} {}", one_line(rule)), inner, Style::default());
                }
                out.push(Line::default());
                text_rows(&mut out, "Removed entries can be restored by re-adding them verbatim.", inner, dim);
                out.push(Line::default());
                for (index, label) in FLAGGED_OPTIONS.iter().enumerate() {
                    out.push(option_row(label, None, index == *focus, accent, dim));
                }
                out.push(Line::default());
                out.push(guide("Your setup is saved either way \u{b7} Enter to confirm \u{b7} Esc to skip", Escape::Named("skip"), theme));
            }
            Step::Pick { flagged, focus, selected, .. } => {
                out.extend(head(width, "Pick which to remove", theme.suggestion));
                out.push(Line::default());
                let success = Style::default().fg(theme.success);
                for (index, rule) in flagged.iter().enumerate() {
                    let focused = index == *focus;
                    let chosen = selected.contains(rule);
                    out.push(Line::from(vec![
                        Span::raw("  "),
                        pointer(focused, accent),
                        Span::raw(" "),
                        Span::styled(if chosen { "[\u{2714}]" } else { "[ ]" }, if chosen { success } else { Style::default() }),
                        Span::raw(" "),
                        Span::styled(one_line(rule), if focused { accent } else { Style::default() }),
                    ]));
                }
                let on_submit = *focus == flagged.len();
                out.push(Line::from(vec![
                    Span::raw("  "),
                    pointer(on_submit, accent),
                    Span::raw("    "),
                    Span::styled("Remove selected", if on_submit { accent } else { Style::default() }.add_modifier(Modifier::BOLD)),
                ]));
                out.push(Line::default());
                out.push(guide("Your setup is saved either way \u{b7} Enter to confirm \u{b7} Esc to skip", Escape::Named("skip"), theme));
            }
        }
        out
    }
}

fn pointer(focused: bool, accent: Style) -> Span<'static> {
    if focused {
        Span::styled("\u{276f}", accent)
    } else {
        Span::raw(" ")
    }
}

fn option_row(label: &str, index: Option<usize>, focused: bool, accent: Style, dim: Style) -> Line<'static> {
    let mut spans = vec![Span::raw("  "), pointer(focused, accent), Span::raw(" ")];
    if let Some(index) = index {
        spans.push(Span::styled(format!("{index}. "), dim));
    }
    spans.push(Span::styled(label.to_string(), if focused { accent } else { Style::default() }));
    Line::from(spans)
}

fn text_rows(out: &mut Vec<Line<'static>>, text: &str, width: usize, style: Style) {
    for row in wrap_ansi(text, width, false) {
        out.push(Line::from(vec![Span::raw("  "), Span::styled(row, style)]));
    }
}

fn one_line(text: &str) -> String {
    text.chars().map(|ch| if matches!(ch, '\n' | '\r' | '\u{2028}' | '\u{2029}') { '\u{fffd}' } else { ch }).collect()
}

pub(in crate::tui) fn notice_lines(text: &str, width: u16, theme: &Theme, lines: &mut Vec<Line<'static>>) {
    if crate::tui::panel::screen_reader_mode() {
        lines.extend(wrap_ansi(text, width as usize, false).into_iter().map(Line::from));
        return;
    }
    if !lines.is_empty() {
        lines.push(Line::from(""));
    }
    let style = theme.dim_style();
    let body = style.add_modifier(ratatui::style::Modifier::ITALIC);
    let mut first = true;
    for line in text.trim().split('\n') {
        if line.is_empty() && !first {
            lines.push(Line::default());
            continue;
        }
        for row in wrap_ansi(line, (width as usize).saturating_sub(10), false) {
            let mut spans = if first { vec![Span::styled("\u{2237}", style), Span::raw(" ")] } else { vec![Span::raw("  ")] };
            first = false;
            spans.push(Span::styled(row, body));
            lines.push(Line::from(spans));
        }
    }
}

pub(super) fn command(app: &mut App, args: &str) {
    let answer = if !args.trim().is_empty() {
        Some(ARGS)
    } else {
        match RUN.lock().unwrap_or_else(|error| error.into_inner()).as_ref() {
            Some(Run::Scanning { .. }) => Some(RUNNING),
            Some(_) => Some(WRAPPING_UP),
            None => super::auto_mode_setup_blocked(app.rt.bare),
        }
    };
    match answer {
        Some(text) => app.items.push(UiItem::CommandResult(text.into())),
        None => {
            let step = if setup::has_existing_config() { Step::Existing { focus: 0 } } else { Step::Confirm { focus: 1 } };
            app.misc_panel = Some(MiscPanel::AutoMode(Dialog::new(step)));
        }
    }
}

pub(super) fn key(app: &mut App, key: KeyEvent) {
    let Some(MiscPanel::AutoMode(dialog)) = app.misc_panel.as_mut() else { return };
    let mode = dialog.mode;
    match dialog.key(key) {
        Outcome::Stay => return,
        Outcome::Cancel => {
            app.misc_panel = None;
            if matches!(app.items.last(), Some(UiItem::User(text)) if text.starts_with('/')) {
                app.items.pop();
            }
        }
        Outcome::Start(answers) => {
            app.misc_panel = None;
            app.items.push(UiItem::CommandResult(STARTED.into()));
            start(app, answers, mode);
        }
        Outcome::Reviewed { accepted } => {
            // The prompt that comes back shows the effort hint afresh.
            app.hint_at = Instant::now();
            if let Some(MiscPanel::AutoMode(Dialog { step: Step::Review { proposal, mode, .. }, .. })) = app.misc_panel.take() {
                review_answered(app, proposal, mode, accepted);
            }
        }
        Outcome::Removal { saved, remove } => {
            app.hint_at = Instant::now();
            app.misc_panel = None;
            finish_removal(app, saved, remove);
        }
    }
    app.repin();
}

pub(in crate::tui) fn request_lines(app: &App, width: u16) -> Option<Vec<Line<'static>>> {
    match &app.misc_panel {
        Some(MiscPanel::AutoMode(dialog)) if matches!(dialog.step, Step::Review { .. } | Step::Flagged { .. } | Step::Pick { .. }) => {
            Some(dialog.lines(width as usize, &app.theme))
        }
        _ => None,
    }
}

fn set_run(run: Option<Run>) {
    *RUN.lock().unwrap_or_else(|error| error.into_inner()) = run;
}

fn start(app: &mut App, answers: Answers, mode: Mode) {
    let session = match setup::Session::for_runtime(&app.rt) {
        Ok(session) => session,
        Err(error) => {
            crate::skills::debug_log_line(&format!("background auto-mode scan rejected: {error}"));
            app.items.push(UiItem::Warning("Auto-mode setup scan failed: The model call didn\u{2019}t complete. This is usually temporary \u{2014} re-run /auto-mode-setup to try again.".into()));
            return;
        }
    };
    let handle = tokio::spawn(setup::propose(session, app.cwd.clone(), answers));
    set_run(Some(Run::Scanning { mode, handle }));
}

pub(super) fn service(app: &mut App) {
    let mut guard = RUN.lock().unwrap_or_else(|error| error.into_inner());
    match guard.take() {
        Some(Run::Scanning { mode, handle }) if handle.is_finished() => {
            match futures_util::FutureExt::now_or_never(handle) {
                Some(Ok(Ok(proposal))) => *guard = Some(Run::Review { mode, proposal }),
                Some(Ok(Err(failure))) => {
                    app.items.push(UiItem::Warning(format!("Auto-mode setup scan failed: {}", failure.reason)));
                    app.repin();
                }
                Some(Err(error)) => {
                    crate::error_ring::remember_safe(&format!("background auto-mode setup crashed: {error}"));
                    app.items.push(UiItem::Warning(format!("Auto-mode setup hit an unexpected error and stopped: {error}. Re-run /auto-mode-setup to try again.")));
                    app.repin();
                }
                None => *guard = None,
            }
        }
        Some(Run::Review { mode, proposal }) if app.misc_panel.is_none() => {
            app.misc_panel = Some(MiscPanel::AutoMode(Dialog::new(Step::Review { proposal, mode, focus: 0 })));
            *guard = Some(Run::Asking);
            app.repin();
        }
        Some(Run::Flagged { saved, flagged }) if app.misc_panel.is_none() => {
            app.misc_panel = Some(MiscPanel::AutoMode(Dialog::new(Step::Flagged { saved, flagged, focus: 0 })));
            *guard = Some(Run::Asking);
            app.repin();
        }
        other => *guard = other,
    }
}

fn review_answered(app: &mut App, proposal: Proposal, mode: Mode, accepted: bool) {
    if !accepted {
        set_run(None);
        app.items.push(UiItem::SystemNotice(DISCARDED.into()));
        return;
    }
    let saved = match setup::save(mode, Some(&proposal.auto_mode()), &[]) {
        Ok(saved) => saved,
        Err(error) => {
            set_run(None);
            app.items.push(UiItem::Warning(format!("Auto-mode setup couldn\u{2019}t save: {error}. Re-run /auto-mode-setup to try again.")));
            return;
        }
    };
    if proposal.remove_from_permissions_allow.is_empty() {
        set_run(None);
        app.items.push(UiItem::SystemNotice(setup::saved_message(&saved, 0, 0, 0)));
        return;
    }
    set_run(Some(Run::Flagged { saved, flagged: proposal.remove_from_permissions_allow }));
}

fn finish_removal(app: &mut App, saved: Saved, remove: Vec<String>) {
    set_run(None);
    if remove.is_empty() {
        app.items.push(UiItem::SystemNotice(setup::saved_message(&saved, 0, 0, 0)));
        return;
    }
    match setup::save(Mode::Append, None, &remove) {
        Ok(result) => {
            let skipped = if result.skipped { remove.len() } else { 0 };
            app.items.push(UiItem::SystemNotice(setup::saved_message(&saved, result.removed.len(), skipped, result.not_found.len())));
        }
        Err(error) => app.items.push(UiItem::Warning(format!(
            "{}\nNote: removing the flagged permissions.allow entries failed: {error}",
            setup::saved_message(&saved, 0, 0, 0)
        ))),
    }
}
