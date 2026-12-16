use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::checkpoints::Preview;
use crate::tui::markdown::Theme;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Both,
    Conversation,
    Code,
    Summarize,
    SummarizeUpTo,
    Nevermind,
}

const CONTEXT_PLACEHOLDER: &str = "add context (optional)";

impl Action {
    pub(super) fn label(self) -> &'static str {
        match self {
            Action::Both => "Restore code and conversation",
            Action::Conversation => "Restore conversation",
            Action::Code => "Restore code",
            Action::Summarize => "Summarize from here",
            Action::SummarizeUpTo => "Summarize up to here",
            Action::Nevermind => "Never mind",
        }
    }

    fn summarizes(self) -> bool {
        matches!(self, Action::Summarize | Action::SummarizeUpTo)
    }

    fn effect(self) -> &'static str {
        match self {
            Action::Summarize => "Messages after this point will be summarized.",
            Action::SummarizeUpTo => "Earlier messages will be summarized. This message and later ones stay as they are.",
            Action::Both | Action::Conversation => "The conversation goes back to before this message.",
            Action::Code | Action::Nevermind => "The conversation will be unchanged.",
        }
    }
}

const RESTORE_WARNING: &str = "Restored files go back whole, losing later changes by anyone. Bash changes to other files are not undone.";

/// A screen this tall shows every option of the confirmation; a shorter one
/// shows the list's default five (2.1.337 `visibleOptionCount:…Oo<ott?void
/// 0:Uu.length` @358927759, `ott=28` [337-flow]).
const CONFIRM_ALL_ROWS: usize = 28;
const CONFIRM_SHOWN: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Pick,
    Confirm,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Stay,
    Close,
    Restore { uuid: String, action: Action },
    Summarize { uuid: String, direction: crate::compact::partial::Direction, context: Option<String> },
    ResumePrevious(String),
}

const PRE_CLEAR: &str = "\0pre-clear";

#[derive(Clone, Debug)]
pub(super) struct Point {
    pub uuid: String,
    pub text: String,
    pub timestamp: String,
    pub preview: Option<Preview>,
    pub turn: Option<crate::checkpoints::TurnDiffStats>,
}

impl super::App {
    pub(super) fn restore_rewind_draft(&mut self, draft: String, append_typed: bool) {
        let mut text = match super::shell_mode::input_tag(&draft) {
            Some(command) => format!("!{command}"),
            None => draft,
        };
        if append_typed && !self.input.text.trim().is_empty() {
            text.push(' ');
            text.push_str(&self.input.text);
        }
        let mut input = super::InputState::new();
        input.set(text);
        self.replace_prompt_input(input);
    }
}

impl Point {
    fn first_line(&self) -> String {
        let command = super::shell_mode::input_tag(&self.text);
        let mut lines = command.unwrap_or(&self.text).lines();
        let line = lines.next().unwrap_or("").trim();
        if line.is_empty() {
            return "(no prompt)".to_string();
        }
        let prefix = if command.is_some() { "! " } else { "" };
        let suffix = if lines.next().is_some() { "…" } else { "" };
        format!("{prefix}{line}{suffix}")
    }

    fn age(&self) -> String {
        let Ok(stamp) = chrono::DateTime::parse_from_rfc3339(&self.timestamp) else {
            return self.timestamp.clone();
        };
        ago_text(chrono::Utc::now().timestamp_millis() - stamp.timestamp_millis())
    }

    fn metadata(&self) -> String {
        let Some(turn) = &self.turn else { return "No code changes".into() };
        let Some(first) = turn.files_changed.first() else {
            return if turn.has_unchecked_files { "Code changes unknown".into() } else { "No code changes".into() };
        };
        let mut text = if turn.files_changed.len() == 1 { basename(first) } else { format!("{} files changed", turn.files_changed.len()) };
        let counts: Vec<String> = [(turn.insertions, '+'), (turn.deletions, '-')]
            .into_iter()
            .filter(|(count, _)| *count > 0)
            .map(|(count, sign)| format!("{sign}{count}"))
            .collect();
        if !counts.is_empty() {
            text.push(' ');
            text.push_str(&counts.join(" "));
        }
        if turn.has_unchecked_files {
            text.push_str(", other files not checked");
        }
        text
    }
}

fn ago_text(millis: i64) -> String {
    const UNITS: [(i64, &str); 7] =
        [(31_536_000, "y"), (2_592_000, "mo"), (604_800, "w"), (86_400, "d"), (3_600, "h"), (60, "m"), (1, "s")];
    let seconds = millis / 1000;
    for (size, unit) in UNITS {
        if seconds.abs() >= size {
            return format!("{}{unit} ago", (seconds / size).abs());
        }
    }
    "0s ago".to_string()
}

fn basename(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string())
}

pub(super) struct RewindPicker {
    points: Vec<Point>,
    focus: usize,
    stage: Stage,
    code_available: bool,
    summarize: bool,
    actions: Vec<Action>,
    action: usize,
    context_from: String,
    context_up_to: String,
    error: Option<String>,
    notice: Option<String>,
    reader: super::option_list::Scroll,
    /// The first confirmation option on screen.
    top: usize,
    /// How many confirmation options the last frame showed.
    shown: std::cell::Cell<usize>,
}

impl RewindPicker {
    pub(super) fn new(points: Vec<Point>, code_available: bool, summarize: bool) -> RewindPicker {
        let focus = points.len();
        let mut picker = RewindPicker {
            points,
            focus,
            stage: Stage::Pick,
            code_available,
            summarize,
            actions: Vec::new(),
            action: 0,
            context_from: String::new(),
            context_up_to: String::new(),
            error: None,
            notice: None,
            reader: Default::default(),
            top: 0,
            shown: std::cell::Cell::new(CONFIRM_SHOWN),
        };
        picker.actions = picker.build_actions();
        picker
    }

    pub(super) fn with_previous_session(mut self, previous: Option<String>) -> RewindPicker {
        if let Some(id) = previous {
            self.points.insert(0, Point { uuid: PRE_CLEAR.into(), text: id, timestamp: String::new(), preview: None, turn: None });
            self.focus = self.points.len();
        }
        self
    }

    pub(super) fn is_empty(&self) -> bool {
        self.points.is_empty()
    }

    pub(super) fn picking(&self) -> bool {
        self.stage == Stage::Pick
    }

    fn selected(&self) -> Option<&Point> {
        self.points.get(self.focus)
    }

    fn current_row_focused(&self) -> bool {
        self.focus >= self.points.len()
    }

    fn restores_code(&self) -> bool {
        self.code_available && self.selected().and_then(|point| point.preview.as_ref()).is_some_and(|preview| !preview.files_changed.is_empty())
    }

    fn build_actions(&self) -> Vec<Action> {
        let mut actions = if self.restores_code() {
            vec![Action::Both, Action::Conversation, Action::Code]
        } else {
            vec![Action::Conversation]
        };
        if self.summarize {
            actions.extend([Action::Summarize, Action::SummarizeUpTo]);
        }
        actions.push(Action::Nevermind);
        actions
    }

    fn focused_action(&self) -> Option<Action> {
        self.actions.get(self.action).copied()
    }

    fn confirm_shown(&self, rows: usize) -> usize {
        let count = self.actions.len();
        if rows < CONFIRM_ALL_ROWS { CONFIRM_SHOWN.min(count) } else { count }
    }

    /// Moves the confirmation's focus one option, wrapping at either end. The
    /// window follows as the reference's list does: down only past its last
    /// option, up as soon as the focus lands on its first (2.1.337
    /// `focus-next-option`/`focus-previous-option` @350738478 [337-flow]).
    fn move_action(&mut self, down: bool) {
        let count = self.actions.len();
        if count == 0 {
            return;
        }
        let shown = self.shown.get().clamp(1, count);
        if down {
            if self.action + 1 >= count {
                self.action = 0;
                self.top = 0;
            } else {
                self.action += 1;
                if self.action >= self.top + shown {
                    self.top = (self.top + shown + 1).min(count) - shown;
                }
            }
        } else if self.action == 0 {
            self.action = count - 1;
            self.top = count - shown;
        } else {
            self.action -= 1;
            if self.action <= self.top {
                self.top = self.top.saturating_sub(1);
            }
        }
    }

    fn context_mut(&mut self, action: Action) -> Option<&mut String> {
        match action {
            Action::Summarize => Some(&mut self.context_from),
            Action::SummarizeUpTo => Some(&mut self.context_up_to),
            _ => None,
        }
    }

    fn context(&self, action: Action) -> &str {
        match action {
            Action::Summarize => &self.context_from,
            Action::SummarizeUpTo => &self.context_up_to,
            _ => "",
        }
    }

    pub(super) fn report(&mut self, error: Option<String>, skipped_links: u64) {
        self.stage = Stage::Pick;
        match error {
            Some(error) => self.error = Some(error),
            None if skipped_links > 0 => {
                self.notice = Some(format!(
                    "Restored the code, but skipped {skipped_links} {}: {}. Skipped files were left untouched \u{2014} run with --debug for the paths.",
                    if skipped_links == 1 { "file" } else { "files" },
                    crate::checkpoints::SKIPPED_LINKS,
                ));
            }
            None => self.notice = None,
        }
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> Outcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Esc {
            if self.stage == Stage::Confirm {
                self.stage = Stage::Pick;
                self.error = None;
                self.notice = None;
                return Outcome::Stay;
            }
            return Outcome::Close;
        }
        if key.code == KeyCode::Char('c') && ctrl {
            return Outcome::Close;
        }
        let key = if self.stage == Stage::Pick {
            match super::option_list::read_key(self.points.len() + 1, &self.reader, &mut self.focus, key) {
                Some(key) => key,
                None => return Outcome::Stay,
            }
        } else {
            key
        };
        let list = if self.stage == Stage::Pick { crate::keybindings::action(&key, &["MessageSelector", "Select"]) } else { None };
        match self.stage {
            Stage::Pick if matches!(list.as_deref(), Some("select:previous" | "select:next" | "select:first" | "select:last")) => {
                match list.as_deref() {
                    Some("select:previous") => self.focus = self.focus.saturating_sub(1),
                    Some("select:next") => self.focus = (self.focus + 1).min(self.points.len()),
                    Some("select:first") => self.focus = 0,
                    _ => self.focus = self.points.len(),
                }
                Outcome::Stay
            }
            Stage::Pick => match key.code {
                KeyCode::BackTab => {
                    self.focus = self.focus.saturating_sub(1);
                    Outcome::Stay
                }
                KeyCode::Tab => {
                    if self.focus < self.points.len() {
                        self.focus += 1;
                    }
                    Outcome::Stay
                }
                KeyCode::Enter if self.selected().is_some_and(|point| point.uuid == PRE_CLEAR) => {
                    Outcome::ResumePrevious(self.selected().map(|point| point.text.clone()).unwrap_or_default())
                }
                KeyCode::Enter if self.selected().is_some() => {
                    self.stage = Stage::Confirm;
                    self.actions = self.build_actions();
                    self.action = 0;
                    self.top = 0;
                    self.context_from.clear();
                    self.context_up_to.clear();
                    self.error = None;
                    self.notice = None;
                    Outcome::Stay
                }
                // `(current)` is the present: continuing from it changes nothing.
                KeyCode::Enter => Outcome::Close,
                _ => Outcome::Stay,
            },
            Stage::Confirm => match key.code {
                KeyCode::Up | KeyCode::BackTab => {
                    self.move_action(false);
                    Outcome::Stay
                }
                KeyCode::Down | KeyCode::Tab => {
                    self.move_action(true);
                    Outcome::Stay
                }
                KeyCode::Enter => {
                    let Some(action) = self.focused_action() else { return Outcome::Stay };
                    let Some(point) = self.selected() else { return Outcome::Close };
                    if action == Action::Nevermind {
                        self.stage = Stage::Pick;
                        return Outcome::Stay;
                    }
                    if action.summarizes() {
                        let context = self.context(action).trim();
                        let direction = if action == Action::Summarize {
                            crate::compact::partial::Direction::From
                        } else {
                            crate::compact::partial::Direction::UpTo
                        };
                        return Outcome::Summarize {
                            uuid: point.uuid.clone(),
                            direction,
                            context: (!context.is_empty()).then(|| context.to_string()),
                        };
                    }
                    Outcome::Restore { uuid: point.uuid.clone(), action }
                }
                // A summary option is a text field: typing goes into it.
                KeyCode::Backspace => {
                    if let Some(context) = self.focused_action().and_then(|action| self.context_mut(action)) {
                        context.pop();
                    }
                    Outcome::Stay
                }
                KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                    if let Some(context) = self.focused_action().and_then(|action| self.context_mut(action)) {
                        context.push(c);
                    }
                    Outcome::Stay
                }
                _ => Outcome::Stay,
            },
        }
    }

    pub(super) fn lines(&self, width: usize, rows: usize, fullscreen: bool, theme: &Theme) -> Vec<Line<'static>> {
        let dim = theme.dim_style();
        let accent = Style::default().fg(theme.suggestion);
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let indent = "  ";
        let mut out = Vec::new();
        if fullscreen {
            out.push(Line::from("\u{2594}".repeat(width)));
        } else {
            // An empty picker retains the welcome screen's trailing space.
            if !self.is_empty() {
                out.push(Line::default());
            }
            out.push(Line::from("\u{2500}".repeat(width)));
        }
        out.push(Line::from(vec![Span::raw(indent), Span::styled("Rewind", bold)]));
        out.push(Line::default());
        match self.stage {
            Stage::Pick if self.is_empty() => {
                out.push(Line::from(vec![Span::raw(indent), Span::styled("Nothing to rewind to yet.", dim)]));
                out.push(Line::default());
                out.push(Line::styled(format!("{indent}esc to cancel"), dim));
                if !fullscreen { out.push(Line::default()); }
                return out;
            }
            Stage::Pick => {
                let header = if self.code_available {
                    "Restore the code and/or conversation to the point before\u{2026}"
                } else {
                    "Restore the conversation to the point before\u{2026}"
                };
                out.extend(wrapped(indent, header, width, Style::default()));
                out.push(Line::default());
                if let Some(read) = super::option_list::read_by_number(|| self.point_rows(), width.saturating_sub(indent.len()), &self.reader) {
                    out.extend(read.into_iter().map(|line| super::option_list::indent(indent, line)));
                    out.push(Line::default());
                } else {
                let click = |index: usize| {
                    let (code, count) = if index >= self.focus { (KeyCode::Down, index - self.focus) } else { (KeyCode::Up, self.focus - index) };
                    let mut keys = super::hit::presses(code, count);
                    keys.push(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
                    super::hit::Target::option("rewind", keys)
                };
                for (index, point) in self.points.iter().enumerate() {
                    if index > 0 {
                        out.push(Line::default());
                    }
                    let first = out.len();
                    let focused = index == self.focus;
                    let pre_clear = point.uuid == PRE_CLEAR;
                    let mut shown = if pre_clear { format!("/resume {} (previous session)", point.text) } else { point.first_line() };
                    let style = if focused { accent } else { Style::default() };
                    let mut spans = vec![Span::raw(indent), Span::styled(if focused { "\u{276f} " } else { "  " }, style)];
                    if shown.starts_with("! ") && super::shell_mode::input_tag(&point.text).is_some() {
                        shown.remove(0);
                        spans.push(Span::styled("!", Style::default().fg(theme.mode)));
                    }
                    spans.push(Span::styled(shown, style));
                    out.push(Line::from(spans));
                    if !pre_clear {
                        let meta = format!("  {}", point.metadata());
                        out.push(Line::from(vec![Span::raw(indent), Span::styled(truncate(&meta, width.saturating_sub(indent.len())), dim)]));
                    }
                    super::hit::tag_rows(&mut out[first..], &click(index), indent.len(), width);
                }
                out.push(Line::default());
                let current = self.current_row_focused();
                let first = out.len();
                // `(current)` is italic; the pointer before it is not.
                out.push(Line::from(vec![
                    Span::raw(indent),
                    Span::styled(format!("{} ", if current { "\u{276f}" } else { " " }), if current { accent } else { Style::default() }),
                    Span::styled("(current)", if current { accent } else { Style::default() }.add_modifier(Modifier::ITALIC)),
                ]));
                super::hit::tag_rows(&mut out[first..], &click(self.points.len()), indent.len(), width);
                out.extend([Line::default(), Line::default(), Line::default()]);
                }
            }
            Stage::Confirm => {
                let point = self.selected();
                let conversation_only = point.as_ref().is_none_or(|point| point.preview.is_none());
                let prompt = if conversation_only {
                    "Restore the conversation to the point before you sent this message:"
                } else {
                    "Restore to the point before you sent this message:"
                };
                out.extend(wrapped(indent, prompt, width, Style::default()));
                out.push(Line::default());
                if let Some(point) = point {
                    out.push(Line::from(vec![
                        Span::raw(indent),
                        Span::styled("\u{2502} ", dim),
                        Span::styled(point.first_line(), Style::default()),
                    ]));
                    out.push(Line::from(vec![
                        Span::raw(indent),
                        Span::styled("\u{2502} ", dim),
                        Span::styled(format!("({})", point.age()), dim),
                    ]));
                }
                out.push(Line::default());
                if let Some(action) = self.focused_action() {
                    out.extend(wrapped(indent, action.effect(), width, dim));
                    if !action.summarizes() {
                        let restores = self.restores_code() && matches!(action, Action::Both | Action::Code);
                        let code = if restores { self.code_line() } else { "The code will be unchanged.".to_string() };
                        out.extend(wrapped(indent, &code, width, dim));
                    }
                }
                out.push(Line::default());
                let total = self.actions.len();
                let shown = self.confirm_shown(rows);
                self.shown.set(shown);
                // A frame shorter than the last keeps the focus on screen.
                let start = self.top.min(total - shown).min(self.action).max((self.action + 1).saturating_sub(shown));
                let end = start + shown;
                for (index, action) in self.actions.iter().enumerate().take(end).skip(start) {
                    let first = out.len();
                    let focused = index == self.action;
                    let style = if focused { accent } else { Style::default() };
                    // The focus pointer wins the gutter; the window's last and
                    // first rows otherwise point at the options beyond them.
                    let (mark, mark_style) = if focused {
                        ("\u{276f}", accent)
                    } else if index + 1 == end && end < total {
                        ("\u{2193}", dim)
                    } else if index == start && start > 0 {
                        ("\u{2191}", dim)
                    } else {
                        (" ", Style::default())
                    };
                    let label = format!("{}. {}", index + 1, action.label());
                    let (code, count) = if index >= self.action { (KeyCode::Down, index - self.action) } else { (KeyCode::Up, self.action - index) };
                    let mut keys = super::hit::presses(code, count);
                    if !action.summarizes() {
                        keys.push(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
                    }
                    let target = super::hit::Target::option("rewind-restore", keys);
                    let mut spans = vec![Span::raw(indent), Span::styled(mark, mark_style), Span::raw(" "), Span::styled(label, style)];
                    if !action.summarizes() {
                        out.push(Line::from(spans));
                        super::hit::tag_rows(&mut out[first..], &target, indent.len(), width);
                        continue;
                    }
                    let context = self.context(*action);
                    if focused {
                        spans.push(Span::styled(": ", style));
                        if context.is_empty() {
                            let mut chars = CONTEXT_PLACEHOLDER.chars();
                            let first = chars.next().map(String::from).unwrap_or_default();
                            spans.push(Span::styled(first, Style::default().add_modifier(Modifier::REVERSED)));
                            spans.push(Span::styled(chars.as_str().to_string(), dim));
                        } else {
                            spans.push(Span::styled(context.to_string(), style));
                            spans.push(Span::styled(" ", Style::default().add_modifier(Modifier::REVERSED)));
                        }
                    } else if !context.is_empty() {
                        spans.push(Span::styled(format!(": {context}"), style));
                    }
                    out.push(Line::from(spans));
                    super::hit::tag_rows(&mut out[first..], &target, indent.len(), width);
                }
                out.push(Line::default());
                // Under the warning, only a screen that shows every option
                // keeps a blank row before the key hint.
                if self.restores_code() {
                    out.extend(wrapped(indent, &format!("\u{26a0} {RESTORE_WARNING}"), width, dim));
                    if rows >= CONFIRM_ALL_ROWS {
                        out.push(Line::default());
                    }
                }
            }
        }
        if let Some(error) = &self.error {
            out.push(Line::from(Span::styled(error.clone(), Style::default().fg(theme.error))));
        } else if let Some(notice) = &self.notice {
            out.push(Line::from(Span::styled(notice.clone(), dim)));
        }
        if self.stage == Stage::Pick {
            // The byline names the arrows unless a screen reader picks by number.
            let navigate = if super::panel::screen_reader_mode() { "" } else { "\u{2191}/\u{2193} to navigate \u{b7} " };
            out.push(Line::from(Span::styled(format!("{indent}{navigate}enter to continue \u{b7} esc to cancel"), dim)));
        } else {
            out.push(Line::from(Span::styled(format!("{indent}enter to confirm \u{b7} esc to go back"), dim)));
        }
        // The key hint is the dialog's last row: a screen it overflows ends
        // with the hint over the cursor's row, as 2.1.346's does.
        out
    }

    fn code_line(&self) -> String {
        let Some(preview) = self.selected().and_then(|point| point.preview.as_ref()) else {
            return "The code will be unchanged.".into();
        };
        if preview.files_changed.is_empty() {
            return "The code has not changed (nothing will be restored).".into();
        }
        let names: Vec<String> = preview.files_changed.iter().map(|path| basename(path)).collect();
        let subject = match names.len() {
            1 => names[0].clone(),
            2 => format!("{} and {}", names[0], names[1]),
            count => format!("{} and {} other files", names[0], count - 1),
        };
        format!("The code will be restored +{} -{} in {subject}.", preview.insertions, preview.deletions)
    }

    fn point_rows(&self) -> Vec<super::option_list::Row> {
        use super::option_list::{Item, Row};
        let mut rows: Vec<Row> = self
            .points
            .iter()
            .map(|point| {
                Row::Item(if point.uuid == PRE_CLEAR {
                    Item { label: format!("/resume {} (previous session)", point.text), ..Item::default() }
                } else {
                    Item { label: point.first_line(), description: Some(point.metadata()), ..Item::default() }
                })
            })
            .collect();
        rows.push(Row::Item(Item { label: "(current)".into(), ..Item::default() }));
        rows
    }
}

fn wrapped(indent: &str, text: &str, width: usize, style: Style) -> Vec<Line<'static>> {
    let avail = width.saturating_sub(indent.chars().count() + 2).max(1);
    let mut rows: Vec<String> = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        let extra = if line.is_empty() { word.chars().count() } else { line.chars().count() + 1 + word.chars().count() };
        if extra > avail && !line.is_empty() {
            rows.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() {
        rows.push(line);
    }
    rows.into_iter()
        .map(|row| Line::from(vec![Span::raw(indent.to_string()), Span::styled(row, style)]))
        .collect()
}

fn truncate(text: &str, width: usize) -> String {
    use bun_width::StringWidth;
    use unicode_width::UnicodeWidthChar;
    if text.width() <= width {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let advance = ch.width().unwrap_or(0);
        if used + advance + 1 > width {
            break;
        }
        used += advance;
        out.push(ch);
    }
    out.push('\u{2026}');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn points() -> Vec<Point> {
        let changed = Preview { files_changed: vec!["/w/src/a.rs".into()], insertions: 3, deletions: 1 };
        vec![
            Point { uuid: "u1".into(), text: "first".into(), timestamp: "1".into(), preview: None, turn: None },
            Point { uuid: "u2".into(), text: "second".into(), timestamp: "2".into(), preview: Some(changed), turn: None },
        ]
    }

    #[test]
    fn the_confirmation_says_what_the_focused_option_restores() {
        let theme = Theme::default();
        let mut picker = RewindPicker::new(points(), true, false);
        let header = plain_text(&picker.lines(120, 40, false, &theme));
        assert!(header.contains("  Restore the code and/or conversation to the point before\u{2026}"), "{header}");
        picker.key(key(KeyCode::Up));
        picker.key(key(KeyCode::Enter));
        let lines = picker.lines(120, 40, false, &theme);
        let shown = plain_text(&lines);
        assert!(shown.contains("  Restore to the point before you sent this message:"), "{shown}");
        assert!(shown.contains("  The conversation goes back to before this message.\n  The code will be restored +3 -1 in a.rs."), "{shown}");
        assert!(shown.contains("\u{26a0} Restored files go back whole, losing later changes by anyone. Bash changes to other files are not undone."), "{shown}");
        assert!(!shown.contains("Confirm you want") && !shown.contains("forked"), "{shown}");
        let prompt = lines.iter().find(|line| line.spans.iter().any(|span| span.content.contains("Restore to the point"))).unwrap();
        assert_eq!(prompt.spans[1].style, Style::default(), "the prompt is plain, not dim");
        picker.key(key(KeyCode::Down));
        assert!(plain_text(&picker.lines(120, 40, false, &theme)).contains("  The conversation goes back to before this message.\n  The code will be unchanged."));
        picker.action = picker.actions.len() - 1;
        assert!(plain_text(&picker.lines(120, 40, false, &theme)).contains("  The conversation will be unchanged.\n  The code will be unchanged."));
        let mut picker = RewindPicker::new(points(), true, false);
        picker.key(key(KeyCode::Up));
        picker.key(key(KeyCode::Up));
        picker.key(key(KeyCode::Enter));
        assert_eq!(picker.actions, vec![Action::Conversation, Action::Nevermind]);
        let shown = plain_text(&picker.lines(120, 40, false, &theme));
        assert!(shown.contains("  Restore the conversation to the point before you sent this message:"), "{shown}");
        assert!(!shown.contains("Restored files go back whole"), "{shown}");
        let picker = RewindPicker::new(points(), false, false);
        assert!(plain_text(&picker.lines(120, 40, false, &theme)).contains("  Restore the conversation to the point before\u{2026}"));
    }

    #[test]
    fn a_short_screen_scrolls_five_confirmation_options_and_a_tall_one_shows_all() {
        let theme = Theme::default();
        let mut picker = RewindPicker::new(points(), true, true);
        picker.key(key(KeyCode::Up));
        picker.key(key(KeyCode::Enter));
        // Everything under the effect lines, as 2.1.346 draws it at 100 columns.
        let below = |picker: &RewindPicker, rows: usize| {
            let shown = plain_text(&picker.lines(100, rows, false, &theme));
            let lines: Vec<&str> = shown.split('\n').collect();
            let at = lines.iter().position(|line| line.starts_with("  The code ")).unwrap();
            lines[at + 1..].join("\n")
        };
        let warning = "  \u{26a0} Restored files go back whole, losing later changes by anyone. Bash changes to other files are\n  not undone.";
        let hint = "  enter to confirm \u{b7} esc to go back";
        let first = format!(
            "\n  \u{276f} 1. Restore code and conversation\n    2. Restore conversation\n    3. Restore code\n    4. Summarize from here\n  \u{2193} 5. Summarize up to here\n\n{warning}\n{hint}"
        );
        assert_eq!(below(&picker, 24), first);
        for _ in 0..5 {
            picker.key(key(KeyCode::Down));
        }
        let last = format!(
            "\n  \u{2191} 2. Restore conversation\n    3. Restore code\n    4. Summarize from here\n    5. Summarize up to here\n  \u{276f} 6. Never mind\n\n{warning}\n{hint}"
        );
        assert_eq!(below(&picker, 24), last);
        picker.key(key(KeyCode::Down));
        assert_eq!(below(&picker, 24), first, "down from the last option wraps to the first");
        picker.key(key(KeyCode::Up));
        assert_eq!(below(&picker, 24), last, "up from the first option wraps to the last");
        for _ in 0..4 {
            picker.key(key(KeyCode::Up));
        }
        assert_eq!(
            below(&picker, 24),
            format!("\n    1. Restore code and conversation\n  \u{276f} 2. Restore conversation\n    3. Restore code\n    4. Summarize from here\n  \u{2193} 5. Summarize up to here\n\n{warning}\n{hint}")
        );
        assert_eq!(
            below(&picker, 28),
            format!("\n    1. Restore code and conversation\n  \u{276f} 2. Restore conversation\n    3. Restore code\n    4. Summarize from here\n    5. Summarize up to here\n    6. Never mind\n\n{warning}\n\n{hint}")
        );
        // Without the warning the hint follows one blank row on any screen.
        let mut picker = RewindPicker::new(points(), false, true);
        picker.key(key(KeyCode::Up));
        picker.key(key(KeyCode::Enter));
        let plain = format!("\n  \u{276f} 1. Restore conversation\n    2. Summarize from here\n    3. Summarize up to here\n    4. Never mind\n\n{hint}");
        assert_eq!(below(&picker, 24), plain);
        assert_eq!(below(&picker, 40), plain);
    }

    #[test]
    fn a_point_row_names_its_own_turn_changes() {
        let row = |files: &[&str], insertions, deletions, unchecked| {
            let turn = crate::checkpoints::TurnDiffStats {
                files_changed: files.iter().map(|file| file.to_string()).collect(),
                insertions,
                deletions,
                has_unchecked_files: unchecked,
            };
            Point { uuid: "u".into(), text: "t".into(), timestamp: "1".into(), preview: None, turn: Some(turn) }.metadata()
        };
        assert_eq!(row(&["/w/src/a.rs"], 3, 1, false), "a.rs +3 -1");
        assert_eq!(row(&["/w/a.rs", "/w/b.rs"], 0, 2, false), "2 files changed -2");
        assert_eq!(row(&["/w/a.rs"], 0, 0, true), "a.rs, other files not checked");
        assert_eq!(row(&[], 0, 0, true), "Code changes unknown");
        assert_eq!(row(&[], 0, 0, false), "No code changes");
    }

    #[tokio::test]
    async fn rewind_shell_command_restores_an_editable_shell_prompt() {
        let cwd = std::env::temp_dir().join(format!("rewind-shell-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let (mut app, _events) = super::super::App::for_test(&cwd);
        let mut point = points().pop().unwrap();
        point.text = "<bash-input>echo café && echo '<ok>'</bash-input>".into();
        assert_eq!(point.first_line(), "! echo café && echo '<ok>'");
        app.input.set("/rewind".into());
        app.restore_rewind_draft(point.text, false);
        assert!(app.shell.is_bash());
        assert_eq!(app.input.text, "echo café && echo '<ok>'");
        assert_eq!(app.input.cursor, app.input.text.chars().count());
        let _ = std::fs::remove_dir_all(&cwd);
    }

    fn picker() -> RewindPicker {
        RewindPicker::new(points(), true, false)
    }

    fn plain_text(lines: &[Line<'static>]) -> String {
        lines
            .iter()
            .map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn the_current_row_starts_focused_and_enter_leaves() {
        let mut picker = picker();
        assert!(picker.selected().is_none());
        let shown = plain_text(&picker.lines(100, 40, false, &Theme::for_name("dark")));
        assert!(shown.contains("enter to continue \u{b7} esc to cancel"), "{shown}");
        assert_eq!(picker.key(key(KeyCode::Enter)), Outcome::Close);
    }

    #[test]
    fn the_list_moves_on_the_select_actions() {
        let mut picker = picker();
        picker.key(key(KeyCode::Char('k')));
        assert_eq!(picker.selected().unwrap().uuid, "u2");
        picker.key(key(KeyCode::Home));
        assert_eq!(picker.selected().unwrap().uuid, "u1");
        picker.key(key(KeyCode::Char('j')));
        assert_eq!(picker.selected().unwrap().uuid, "u2");
        picker.key(key(KeyCode::End));
        assert!(picker.selected().is_none());
    }

    #[test]
    fn the_newest_point_takes_enter_after_one_step_up() {
        let mut picker = picker();
        assert_eq!(picker.key(key(KeyCode::Up)), Outcome::Stay);
        assert_eq!(picker.selected().unwrap().uuid, "u2");
        assert_eq!(picker.key(key(KeyCode::Enter)), Outcome::Stay);
        let labels: Vec<&str> = picker.actions.iter().map(|action| action.label()).collect();
        assert_eq!(labels, vec!["Restore code and conversation", "Restore conversation", "Restore code", "Never mind"]);
        assert_eq!(
            picker.key(key(KeyCode::Enter)),
            Outcome::Restore { uuid: "u2".into(), action: Action::Both }
        );
    }

    #[test]
    fn esc_steps_back_then_closes() {
        let mut picker = picker();
        picker.key(key(KeyCode::Up));
        picker.key(key(KeyCode::Enter));
        assert_eq!(picker.key(key(KeyCode::Esc)), Outcome::Stay);
        assert_eq!(picker.key(key(KeyCode::Esc)), Outcome::Close);
    }

    #[test]
    fn never_mind_returns_to_the_list() {
        let mut picker = picker();
        picker.key(key(KeyCode::Up));
        picker.key(key(KeyCode::Enter));
        picker.action = picker.actions.len() - 1;
        assert_eq!(picker.key(key(KeyCode::Enter)), Outcome::Stay);
        assert_eq!(picker.stage, Stage::Pick);
    }

    #[test]
    fn esc_leaves_the_confirmation_without_restoring() {
        let mut picker = picker();
        picker.key(key(KeyCode::Up));
        picker.key(key(KeyCode::Enter));
        assert_eq!(picker.key(key(KeyCode::Esc)), Outcome::Stay);
        assert_eq!(picker.stage, Stage::Pick);
    }

    #[test]
    fn an_empty_dialog_says_nothing_to_rewind_to() {
        let picker = RewindPicker::new(Vec::new(), false, false);
        let shown = plain_text(&picker.lines(100, 40, false, &Theme::for_name("dark")));
        assert!(shown.ends_with("  Rewind\n\n  Nothing to rewind to yet.\n\n  esc to cancel\n"), "{shown}");
    }

    #[test]
    fn a_session_that_can_compact_offers_both_summaries_with_context() {
        let mut picker = RewindPicker::new(points(), false, true);
        picker.key(key(KeyCode::Up));
        picker.key(key(KeyCode::Enter));
        let labels: Vec<&str> = picker.actions.iter().map(|action| action.label()).collect();
        assert_eq!(labels, vec!["Restore conversation", "Summarize from here", "Summarize up to here", "Never mind"]);
        picker.key(key(KeyCode::Down));
        let theme = Theme::default();
        let shown = plain_text(&picker.lines(120, 40, false, &theme));
        assert!(shown.contains("Messages after this point will be summarized."), "{shown}");
        assert!(!shown.contains("The conversation will be forked."), "{shown}");
        assert!(shown.contains("\u{276f} 2. Summarize from here: add context (optional)"), "{shown}");
        for c in "keep the API notes ".chars() {
            assert_eq!(picker.key(key(KeyCode::Char(c))), Outcome::Stay);
        }
        picker.key(key(KeyCode::Backspace));
        assert_eq!(
            picker.key(key(KeyCode::Enter)),
            Outcome::Summarize { uuid: "u2".into(), direction: crate::compact::partial::Direction::From, context: Some("keep the API notes".into()) }
        );
        picker.key(key(KeyCode::Down));
        let shown = plain_text(&picker.lines(120, 40, false, &theme));
        assert!(shown.contains("Earlier messages will be summarized. This message and later ones stay as they are."), "{shown}");
        assert!(shown.contains("  2. Summarize from here: keep the API notes"), "{shown}");
        assert_eq!(
            picker.key(key(KeyCode::Enter)),
            Outcome::Summarize { uuid: "u2".into(), direction: crate::compact::partial::Direction::UpTo, context: None }
        );
    }

    #[test]
    fn the_session_before_clear_heads_the_list_and_resumes() {
        let mut picker = RewindPicker::new(points(), true, false).with_previous_session(Some("prev-id".into()));
        let theme = Theme::default();
        let shown = plain_text(&picker.lines(120, 40, false, &theme));
        let first_point = shown.find(&points()[0].first_line()).expect("first point");
        let previous = shown.find("  /resume prev-id (previous session)").expect("pre-clear row");
        assert!(previous < first_point, "{shown}");
        for _ in 0..=points().len() {
            picker.key(key(KeyCode::Up));
        }
        assert_eq!(picker.key(key(KeyCode::Enter)), Outcome::ResumePrevious("prev-id".into()));
        let unchanged = RewindPicker::new(points(), true, false).with_previous_session(None);
        assert!(!plain_text(&unchanged.lines(120, 40, false, &theme)).contains("previous session"));
    }

    #[test]
    fn typing_on_a_restore_option_changes_nothing() {
        let mut picker = RewindPicker::new(points(), false, true);
        picker.key(key(KeyCode::Up));
        picker.key(key(KeyCode::Enter));
        assert_eq!(picker.key(key(KeyCode::Char('x'))), Outcome::Stay);
        assert!(picker.context_from.is_empty() && picker.context_up_to.is_empty());
        assert_eq!(picker.key(key(KeyCode::Enter)), Outcome::Restore { uuid: "u2".into(), action: Action::Conversation });
    }

    #[test]
    fn a_screen_reader_reads_the_points_by_number_and_chooses_the_typed_one() {
        super::super::panel::set_screen_reader(Some(true));
        let mut picker = picker();
        let theme = Theme::default();
        let shown = plain_text(&picker.lines(120, 40, false, &theme));
        assert!(shown.contains("  1. first. No code changes\n  2. second. No code changes\n  3. (current)\n  Select with numbers [1-3]. Then Enter to submit:"), "{shown}");
        assert_eq!(picker.key(key(KeyCode::Up)), Outcome::Stay);
        assert!(picker.selected().is_none(), "arrows move nothing");
        picker.key(key(KeyCode::Char('1')));
        assert_eq!(picker.key(key(KeyCode::Enter)), Outcome::Stay);
        super::super::panel::set_screen_reader(None);
        assert_eq!(picker.stage, Stage::Confirm);
        assert_eq!(picker.selected().unwrap().uuid, "u1");
    }
}
