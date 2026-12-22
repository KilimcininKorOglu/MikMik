use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::{Map, Value};
use bun_width::{CharWidth, StringWidth};

use super::markdown::Theme;

pub(super) enum AskOutcome {
    Answer(Value),
    /// Esc with words typed: the question goes unanswered and the words go
    /// to the prompt.
    Draft(String),
    Cancel,
}

impl AskOutcome {
    pub(super) fn draft(&self) -> Option<&str> {
        match self {
            AskOutcome::Draft(text) => Some(text),
            _ => None,
        }
    }
}

pub(super) fn decision(outcome: AskOutcome) -> super::permission_dialog::KeyOutcome {
    use super::permission_dialog::KeyOutcome;
    use crate::agent::PermissionResponse;
    let (response, stops) = match outcome {
        AskOutcome::Answer(input) => (PermissionResponse::Allow { updates: Vec::new(), feedback: None, input: Some(input) }, false),
        AskOutcome::Draft(_) | AskOutcome::Cancel => (PermissionResponse::Deny { feedback: None }, true),
    };
    KeyOutcome::Decided { response, mode: None, stops, feedback: None }
}

struct Question {
    text: String,
    header: String,
    options: Vec<(String, String)>,
    multi: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Choice {
    Option(usize),
    Other,
}

#[derive(Default)]
struct QState {
    cursor: usize,
    selected: Option<Choice>,
    checked: Vec<bool>,
    other_checked: bool,
    text: String,
    caret: usize,
}

pub(super) struct AskDialog {
    input: Value,
    questions: Vec<Question>,
    states: Vec<QState>,
    answers: Map<String, Value>,
    tab: usize,
    review_cursor: usize,
    reader: super::panel::ReaderEntry,
    edit_requested: bool,
    afk: Option<super::ask_afk::AfkTimer>,
    tallest: std::cell::Cell<(u16, usize)>,
}

const PLACEHOLDER: &str = "Type something else";

impl AskDialog {
    pub(super) fn new(input: &Value) -> Option<AskDialog> {
        let list = input.get("questions")?.as_array()?;
        if list.is_empty() {
            return None;
        }
        let mut questions = Vec::with_capacity(list.len());
        for q in list {
            let text = q.get("question")?.as_str()?.to_string();
            let header = q.get("header").and_then(Value::as_str).unwrap_or("").to_string();
            let options = q
                .get("options")
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter()
                        .map(|o| {
                            let field = |k: &str| o.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                            (field("label"), field("description"))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let multi = q.get("multiSelect").and_then(Value::as_bool).unwrap_or(false);
            questions.push(Question { text, header, options, multi });
        }
        let states = questions
            .iter()
            .map(|q| QState { checked: vec![false; q.options.len()], ..QState::default() })
            .collect();
        Some(AskDialog {
            input: input.clone(),
            questions,
            states,
            answers: Map::new(),
            tab: 0,
            review_cursor: 0,
            reader: Default::default(),
            edit_requested: false,
            afk: super::ask_afk::AfkTimer::arm(std::time::Instant::now()),
            tallest: std::cell::Cell::new((0, 0)),
        })
    }

    fn hide_submit_tab(&self) -> bool {
        self.questions.len() == 1 && !self.questions[0].multi
    }

    fn in_review(&self) -> bool {
        self.tab >= self.questions.len()
    }

    fn answered(&self, index: usize) -> bool {
        self.answers
            .get(&self.questions[index].text)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
    }

    // Row indices within a question tab: the options, the free-text row,
    // then the multi-select Submit/Next row.
    fn other_row(&self, q: usize) -> usize {
        self.questions[q].options.len()
    }

    fn last_row(&self, q: usize) -> usize {
        self.other_row(q) + usize::from(self.questions[q].multi)
    }

    fn focus_row(&mut self, row: usize) {
        let q = self.tab;
        self.states[q].cursor = row;
    }

    fn switch_tab(&mut self, tab: usize) {
        self.tab = tab;
        self.review_cursor = 0;
    }

    fn max_tab(&self) -> usize {
        if self.hide_submit_tab() { 0 } else { self.questions.len() }
    }

    fn submitted(&self, answers: Map<String, Value>) -> AskOutcome {
        let mut out = match &self.input {
            Value::Object(map) => map.clone(),
            _ => Map::new(),
        };
        out.insert("answers".into(), Value::Object(answers));
        out.insert("annotations".into(), Value::Object(Map::new()));
        AskOutcome::Answer(Value::Object(out))
    }

    fn multi_answer(&self, q: usize) -> String {
        let question = &self.questions[q];
        let st = &self.states[q];
        let mut values: Vec<&str> = question
            .options
            .iter()
            .zip(&st.checked)
            .filter(|(_, on)| **on)
            .map(|((label, _), _)| label.as_str())
            .collect();
        if st.other_checked && !st.text.is_empty() {
            values.push(&st.text);
        }
        crate::tools::ask_user::join_labels(&values)
    }

    fn sync_multi_answer(&mut self, q: usize) {
        let answer = self.multi_answer(q);
        self.answers.insert(self.questions[q].text.clone(), Value::String(answer));
    }

    fn choose(&mut self, choice: Choice) -> Option<AskOutcome> {
        let q = self.tab;
        let answer = match choice {
            Choice::Option(i) => self.questions[q].options[i].0.clone(),
            Choice::Other => self.states[q].text.clone(),
        };
        self.states[q].selected = Some(choice);
        self.answer(answer)
    }

    fn answer(&mut self, answer: String) -> Option<AskOutcome> {
        let q = self.tab;
        if self.questions.len() == 1 {
            let mut answers = self.answers.clone();
            answers.insert(self.questions[q].text.clone(), Value::String(answer));
            return Some(self.submitted(answers));
        }
        self.answers.insert(self.questions[q].text.clone(), Value::String(answer));
        self.switch_tab(q + 1);
        None
    }

    fn toggle(&mut self, option: usize) {
        let q = self.tab;
        self.states[q].checked[option] = !self.states[q].checked[option];
        self.sync_multi_answer(q);
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> Option<AskOutcome> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        if super::panel::lists_read_by_number() {
            return self.reader_key(key);
        }
        if key.code == KeyCode::Esc {
            let typed = self.states.get(self.tab).map_or("", |st| st.text.as_str());
            if !self.in_review() && !typed.trim().is_empty() {
                return Some(AskOutcome::Draft(typed.to_string()));
            }
            return Some(AskOutcome::Cancel);
        }
        if self.in_review() {
            return self.review_key(key);
        }
        let q = self.tab;
        let row = self.states[q].cursor;
        let other = self.other_row(q);
        let last = self.last_row(q);
        let multi = self.questions[q].multi;
        let n = self.questions[q].options.len();
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        if row == other && crate::keybindings::action(&key, &["Chat"]).as_deref() == Some("chat:externalEditor") {
            self.edit_requested = true;
            return None;
        }
        // Typing on an option answers in the person's own words: the
        // letters land in the free-text row. Digits keep picking options
        // and Space keeps toggling them.
        if row < n {
            if let KeyCode::Char(typed) = key.code {
                let shortcut = super::panel::halfwidth(typed).is_ascii_digit() || super::panel::halfwidth(typed) == ' ';
                if !ctrl && !alt && !shortcut {
                    self.focus_row(other);
                    self.text_key(key);
                    return None;
                }
            }
        }
        if row == other && self.text_key(key) {
            return None;
        }
        let code = match key.code {
            KeyCode::Char(typed) => KeyCode::Char(super::panel::halfwidth(typed)),
            code => code,
        };
        match code {
            KeyCode::Up => {
                // The first option wraps to the list's last entry, the
                // free-text row; Submit sits outside the list.
                self.focus_row(if row > 0 { row - 1 } else { other });
            }
            KeyCode::Char('p') if ctrl => {
                if row > 0 {
                    self.focus_row(row - 1);
                }
            }
            KeyCode::Down => {
                if row < last {
                    self.focus_row(row + 1);
                }
            }
            KeyCode::Char('n') if ctrl => {
                if row < last {
                    self.focus_row(row + 1);
                }
            }
            KeyCode::Tab | KeyCode::Right => {
                if self.tab < self.max_tab() {
                    self.switch_tab(self.tab + 1);
                }
            }
            KeyCode::BackTab | KeyCode::Left => {
                if self.tab > 0 {
                    self.switch_tab(self.tab - 1);
                }
            }
            KeyCode::Enter => {
                if row < n {
                    if multi {
                        self.toggle(row);
                    } else {
                        return self.choose(Choice::Option(row));
                    }
                } else if row == other {
                    let has_text = !self.states[q].text.trim().is_empty();
                    if multi {
                        self.focus_row(last);
                    } else if has_text {
                        return self.choose(Choice::Other);
                    }
                } else {
                    if self.questions.len() == 1 && self.answered(q) {
                        return Some(self.submitted(self.answers.clone()));
                    }
                    self.switch_tab(self.tab + 1);
                }
            }
            KeyCode::Char(' ') if multi && row < n => self.toggle(row),
            KeyCode::Char(c @ '1'..='9') if !ctrl && !alt => {
                let digit = c as usize - '0' as usize;
                if digit <= n {
                    if multi {
                        self.toggle(digit - 1);
                    } else {
                        self.states[q].cursor = digit - 1;
                        return self.choose(Choice::Option(digit - 1));
                    }
                } else if digit == n + 1 {
                    self.focus_row(other);
                }
            }
            _ => {}
        }
        None
    }

    fn reader_key(&mut self, key: KeyEvent) -> Option<AskOutcome> {
        let q = self.tab;
        let plain = !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        if self.in_review() {
            match key.code {
                KeyCode::Esc => return Some(AskOutcome::Cancel),
                KeyCode::Char(c) if plain => self.reader.typed.push(c),
                KeyCode::Backspace | KeyCode::Delete => { self.reader.typed.pop(); }
                KeyCode::Enter => match self.reader.typed.trim() {
                    "y" | "Y" => return Some(self.submitted(self.answers.clone())),
                    "n" | "N" => return Some(AskOutcome::Cancel),
                    _ => self.reader.typed.clear(),
                },
                _ => {}
            }
            return None;
        }
        let other = self.other_row(q);
        let count = other + 1;
        let multi = self.questions[q].multi;
        if self.states[q].cursor == other {
            match key.code {
                KeyCode::Esc => {
                    self.states[q].text.clear();
                    self.states[q].caret = 0;
                    self.focus_row(0);
                }
                KeyCode::Enter if !self.states[q].text.trim().is_empty() => {
                    if multi {
                        self.states[q].other_checked = true;
                        return self.answer(self.multi_answer(q));
                    }
                    return self.choose(Choice::Other);
                }
                _ => { self.text_key(key); }
            }
            return None;
        }
        if key.code == KeyCode::Esc {
            return Some(AskOutcome::Cancel);
        }
        if multi && !self.reader.stray {
            match key.code {
                KeyCode::Char(c @ (',' | ' ')) if plain => {
                    self.reader.typed.push(c);
                    return None;
                }
                KeyCode::Enter => {
                    let typed = std::mem::take(&mut self.reader.typed);
                    let checked = &mut self.states[q].checked;
                    checked.fill(false);
                    let mut free_text = false;
                    for token in typed.split([',', ' ']).filter(|part| !part.is_empty()) {
                        let Some(number) = token.parse::<usize>().ok().filter(|n| (1..=count).contains(n)) else {
                            self.reader.note = Some(format!("\"{token}\" isn't an option. Enter numbers between 1 and {count}, comma- or space-separated."));
                            return None;
                        };
                        if number == count {
                            free_text = true;
                        } else {
                            checked[number - 1] = true;
                        }
                    }
                    if free_text {
                        self.focus_row(other);
                    } else if self.states[q].checked.iter().any(|on| *on) {
                        return self.answer(self.multi_answer(q));
                    }
                    return None;
                }
                _ => {}
            }
        }
        if let (super::panel::ReaderKey::Submit, Some(index)) = self.reader.key(key, count, true, &|_| false) {
            self.focus_row(index);
            if index < other {
                return self.choose(Choice::Option(index));
            }
        }
        None
    }

    pub(super) fn paste(&mut self, text: &str) {
        if text.is_empty() { return; }
        if super::panel::lists_read_by_number() && (self.in_review() || self.states[self.tab].cursor != self.other_row(self.tab)) {
            for c in text.chars().filter(|c| !c.is_control()) {
                self.reader_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
            }
            return;
        }
        if self.in_review() { return; }
        let q = self.tab;
        self.focus_row(self.other_row(q));
        let st = &mut self.states[q];
        let at = st.text.char_indices().nth(st.caret).map_or(st.text.len(), |(at, _)| at);
        st.text.insert_str(at, text);
        st.caret += text.chars().count();
        if self.questions[q].multi {
            st.other_checked = true;
            self.sync_multi_answer(q);
        }
    }

    fn text_key(&mut self, key: KeyEvent) -> bool {
        let q = self.tab;
        let multi = self.questions[q].multi;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let st = &mut self.states[q];
        let len = st.text.chars().count();
        let byte_at = |text: &str, chars: usize| text.char_indices().nth(chars).map_or(text.len(), |(i, _)| i);
        match key.code {
            KeyCode::Char(c) if !ctrl && !alt => {
                let at = byte_at(&st.text, st.caret);
                st.text.insert(at, c);
                st.caret += 1;
            }
            KeyCode::Backspace if st.caret > 0 => {
                let at = byte_at(&st.text, st.caret - 1);
                st.text.remove(at);
                st.caret -= 1;
            }
            KeyCode::Delete if st.caret < len => {
                let at = byte_at(&st.text, st.caret);
                st.text.remove(at);
            }
            KeyCode::Backspace | KeyCode::Delete => return true,
            KeyCode::Left if len > 0 => {
                st.caret = st.caret.saturating_sub(1);
                return true;
            }
            KeyCode::Right if len > 0 => {
                st.caret = (st.caret + 1).min(len);
                return true;
            }
            KeyCode::Home if len > 0 => {
                st.caret = 0;
                return true;
            }
            KeyCode::End if len > 0 => {
                st.caret = len;
                return true;
            }
            KeyCode::Char('a') if ctrl => {
                st.caret = 0;
                return true;
            }
            KeyCode::Char('e') if ctrl => {
                st.caret = len;
                return true;
            }
            _ => return false,
        }
        if multi && !super::panel::screen_reader_mode() {
            let st = &mut self.states[q];
            st.other_checked = !st.text.is_empty();
            self.sync_multi_answer(q);
        }
        true
    }

    fn take_edit(&mut self) -> Option<String> {
        if !std::mem::take(&mut self.edit_requested) || self.in_review() {
            return None;
        }
        Some(self.states[self.tab].text.clone())
    }

    fn finish_edit(&mut self, text: String) {
        let q = self.tab;
        let st = &mut self.states[q];
        st.caret = text.chars().count();
        st.text = text;
        if self.questions[q].multi {
            let st = &mut self.states[q];
            st.other_checked = !st.text.is_empty();
            self.sync_multi_answer(q);
        }
    }
}

pub(super) async fn run_pending_edit(
    app: &mut super::App,
    terminal: &mut ratatui::Terminal<ratatui::backend::CrosstermBackend<crate::ansi::AnsiStdout>>,
) {
    let Some(text) = app.permission.as_mut().and_then(|prompt| prompt.ask.as_mut()).and_then(AskDialog::take_edit) else {
        return;
    };
    if let Ok(Some(edited)) = super::edit_in_temp_file(terminal, &text, None, None).await {
        if edited != text {
            if let Some(ask) = app.permission.as_mut().and_then(|prompt| prompt.ask.as_mut()) {
                ask.finish_edit(edited);
            }
        }
    }
    app.repin();
}

impl AskDialog {
    fn review_key(&mut self, key: KeyEvent) -> Option<AskOutcome> {
        match key.code {
            KeyCode::Up | KeyCode::Down => self.review_cursor = 1 - self.review_cursor,
            KeyCode::Char('1') => return Some(self.submitted(self.answers.clone())),
            KeyCode::Char('2') => return Some(AskOutcome::Cancel),
            KeyCode::Enter => {
                return Some(if self.review_cursor == 0 {
                    self.submitted(self.answers.clone())
                } else {
                    AskOutcome::Cancel
                });
            }
            KeyCode::BackTab | KeyCode::Left => {
                if self.tab > 0 {
                    self.switch_tab(self.tab - 1);
                }
            }
            _ => {}
        }
        None
    }

    pub(super) fn poll_afk(&mut self, now: std::time::Instant, last_interaction: std::time::Instant, focused: Option<bool>) -> Option<AskOutcome> {
        let timer = self.afk.as_mut()?;
        if !timer.poll(now, last_interaction, focused) {
            return None;
        }
        let timeout = timer.timeout_ms();
        let AskOutcome::Answer(mut input) = self.submitted(self.answers.clone()) else { return None };
        input["afkTimeoutMs"] = Value::from(timeout);
        Some(AskOutcome::Answer(input))
    }

    pub(super) fn lines(&self, width: u16, theme: &Theme) -> Vec<Line<'static>> {
        let mut out = self.dialog_lines(width, theme, true);
        if let Some(line) = self.afk.as_ref().and_then(|timer| timer.countdown_line(width.max(1) as usize, theme)) {
            out.push(line);
        }
        if super::hit::fullscreen() {
            let columns = width.max(1) as usize;
            let rows: usize = out.iter().map(|line| line.width().div_ceil(columns).max(1)).sum();
            let (seen_width, seen) = self.tallest.get();
            let tallest = if seen_width == width { seen.max(rows) } else { rows };
            self.tallest.set((width, tallest));
            out.extend((rows..tallest).map(|_| Line::default()));
        }
        out
    }

    pub(super) fn dialog_lines(&self, width: u16, theme: &Theme, active: bool) -> Vec<Line<'static>> {
        if super::panel::lists_read_by_number() {
            return self.reader_lines(width.max(1) as usize, theme, active);
        }
        let mut out = self.content(width, theme, active);
        for line in &mut out[1..] {
            if !line.spans.is_empty() {
                line.spans.insert(0, Span::raw("  "));
            }
        }
        if active {
            out.push(Line::from(vec![Span::raw("  "), self.footer(width.saturating_sub(4) as usize, theme)]));
        }
        out
    }

    fn reader_lines(&self, width: usize, theme: &Theme, active: bool) -> Vec<Line<'static>> {
        let mut lines = self.tab_rows(width, theme, true);
        if self.in_review() {
            for (i, question) in self.questions.iter().enumerate() {
                if let Some(answer) = self.answers.get(&question.text) {
                    lines.push(Line::from(format!("{}: {}", self.header(i), answer_text(answer))));
                }
            }
            lines.push(Line::from("y. Submit answers"));
            lines.push(Line::from("n. Cancel"));
            lines.push(Line::from(format!("Enter y/n: {}", self.reader.typed)));
            lines.push(Line::from("esc to cancel"));
            return lines;
        }
        let question = &self.questions[self.tab];
        let state = &self.states[self.tab];
        lines.push(Line::from(format!("> {}", question.text)));
        let count = question.options.len() + 1;
        for (i, (label, desc)) in question.options.iter().enumerate() {
            lines.push(Line::from(super::panel::read_option(i + 1, label, Some(desc), false, false)));
        }
        lines.push(Line::from(format!("{count}. Other")));
        if active {
            if let Some(note) = &self.reader.note {
                lines.push(Line::from(note.clone()));
            }
            let typed = if self.reader.stray { "[text]" } else { &self.reader.typed };
            let prompt = if state.cursor == count - 1 {
                format!("Enter text for option {count} (Other), or Escape for the list: {}", state.text)
            } else if question.multi {
                format!("Select with numbers [1-{count}] (comma- or space-separated for several). Then Enter to Submit or Escape to cancel: {typed}")
            } else {
                format!("Select with numbers [1-{count}]. Then Enter to submit or Escape to cancel: {typed}")
            };
            lines.extend(super::hard_wrap_width(&prompt, width).into_iter().map(Line::from));
        }
        lines
    }

    fn content(&self, width: u16, theme: &Theme, active: bool) -> Vec<Line<'static>> {
        let width = width.max(1) as usize;
        let dim = theme.dim_style();
        let top_rule = Line::from("─".repeat(width));
        let width = width.saturating_sub(4).max(1);
        let mut out = vec![top_rule];
        out.extend(self.tab_rows(width, theme, crate::terminal_setup::screen_reader()));
        out.push(Line::default());
        if self.in_review() {
            out.extend(self.review_rows(width, theme));
            out.push(Line::default());
            return out;
        }
        let q = self.tab;
        let question = &self.questions[q];
        let st = &self.states[q];
        let title = Style::default();
        for para in question.text.split('\n') {
            out.extend(wrap_line(vec![(para.to_string(), title)], Vec::new(), width));
        }

        let focused = |row: usize| active && st.cursor == row;
        let pointer = |row: usize| -> Vec<Span<'static>> {
            if focused(row) {
                vec![Span::styled("❯", Style::default().fg(theme.suggestion)), Span::raw(" ")]
            } else {
                vec![Span::raw("  ")]
            }
        };
        let success = Style::default().fg(theme.success);
        let accent = Style::default().fg(theme.suggestion);
        let desc_indent = if question.multi { 9 } else { 5 };
        let normal = if active { Style::default() } else { dim };
        let click = |row: usize, then: Option<KeyCode>| {
            let (code, count) = if row >= st.cursor { (KeyCode::Down, row - st.cursor) } else { (KeyCode::Up, st.cursor - row) };
            let mut keys = super::hit::presses(code, count);
            keys.extend(then.map(|code| KeyEvent::new(code, KeyModifiers::NONE)));
            super::hit::Target::option("ask", keys)
        };
        for (i, (label, description)) in question.options.iter().enumerate() {
            let first = out.len();
            let mut prefix = pointer(i);
            prefix.push(Span::styled(format!("{}.", i + 1), dim));
            prefix.push(Span::raw(" "));
            let mut segs = Vec::new();
            if question.multi {
                if st.checked[i] {
                    prefix.push(Span::styled("[✔]", success));
                } else {
                    prefix.push(Span::styled("[ ]", normal));
                }
                prefix.push(Span::raw(" "));
                segs.push((label.clone(), if focused(i) { accent } else { normal }));
            } else {
                let picked = st.selected == Some(Choice::Option(i));
                let style = if picked {
                    success
                } else if focused(i) {
                    accent
                } else {
                    normal
                };
                segs.push((label.clone(), style));
                if picked {
                    segs.push((" ".into(), Style::default()));
                    segs.push(("✔".into(), success));
                }
            }
            out.extend(wrap_line(segs, prefix, width));
            if !description.is_empty() {
                let indent = vec![Span::raw(" ".repeat(desc_indent))];
                for para in description.split('\n') {
                    out.extend(wrap_line(vec![(para.to_string(), dim)], indent.clone(), width));
                }
            }
            if active {
                super::hit::tag_rows(&mut out[first..], &click(i, Some(KeyCode::Enter)), 0, width);
            }
        }

        let other = self.other_row(q);
        let number = format!("{}.", other + 1);
        let other_first = out.len();
        let mut prefix = pointer(other);
        let has_focus = focused(other);
        let mut segs: Vec<(String, Style)> = Vec::new();
        let placeholder = PLACEHOLDER;
        if !question.multi && !has_focus && st.text.is_empty() {
            prefix.push(Span::styled(format!("{number} {placeholder}"), dim));
        } else {
            prefix.push(Span::styled(format!("{number} "), dim));
            if question.multi {
                if st.other_checked {
                    prefix.push(Span::styled("[✔] ", success));
                } else {
                    prefix.push(Span::styled("[ ] ", normal));
                }
            }
            if st.text.is_empty() {
                if has_focus {
                    let mut chars = placeholder.chars();
                    let first = chars.next().unwrap_or(' ');
                    segs.push((first.to_string(), Style::default().add_modifier(Modifier::REVERSED)));
                    segs.push((chars.as_str().to_string(), Style::default().add_modifier(Modifier::DIM)));
                } else {
                    segs.push((placeholder.to_string(), dim));
                }
            } else if has_focus {
                let split = st.text.char_indices().nth(st.caret).map_or(st.text.len(), |(i, _)| i);
                let (before, rest) = st.text.split_at(split);
                let mut rest = rest.chars();
                let at = rest.next();
                if !before.is_empty() {
                    segs.push((before.to_string(), Style::default()));
                }
                segs.push((at.unwrap_or(' ').to_string(), Style::default().add_modifier(Modifier::REVERSED)));
                if !rest.as_str().is_empty() {
                    segs.push((rest.as_str().to_string(), Style::default()));
                }
            } else {
                segs.push((st.text.clone(), Style::default()));
            }
        }
        out.extend(wrap_line(segs, prefix, width));
        if active {
            super::hit::tag_rows(&mut out[other_first..], &click(other, None), 0, width);
        }

        if question.multi {
            let row = other + 1;
            let label = if q + 1 == self.questions.len() { "Submit" } else { "Next" };
            let mut spans = pointer(row);
            spans.push(Span::raw("   "));
            let bold = normal.add_modifier(Modifier::BOLD);
            spans.push(Span::styled(label, if focused(row) { bold.fg(theme.suggestion) } else { bold }));
            out.push(Line::from(spans));
            if active {
                super::hit::tag_rows(out.last_chunk_mut::<1>().unwrap(), &click(row, Some(KeyCode::Enter)), 0, width);
            }
        }

        out.push(Line::from(""));

        out
    }

    fn footer(&self, width: usize, theme: &Theme) -> Span<'static> {
        use crate::keybindings::{byline, key_hint, keys_hint};
        let mut hints = vec![keys_hint(&["up", "down"], "navigate")];
        let mut action = key_hint("enter", "select");
        let mut editor = None;
        if !self.in_review() && self.states[self.tab].cursor >= self.other_row(self.tab) {
            action = key_hint("enter", if self.questions[self.tab].multi { "confirm" } else { "submit" });
            if self.states[self.tab].cursor == self.other_row(self.tab) {
                editor = super::editor_hint();
            }
        } else {
            if self.questions.len() > 1 {
                hints.push(keys_hint(&["left", "right"], "switch"));
            } else if self.in_review() {
                hints.push(key_hint("left", "go back"));
            }
            if !self.in_review() && self.questions[self.tab].multi {
                action = key_hint("space", "toggle");
            }
        }
        hints.push(action);
        hints.extend(editor);
        hints.push(key_hint("escape", "cancel"));
        let mut shown = hints.as_slice();
        let mut used = hints.iter().map(|hint| hint.width()).sum::<usize>() + 3 * (hints.len() - 1);
        while used > width && shown.len() > 2 {
            used -= shown[0].width() + 3;
            shown = &shown[1..];
        }
        Span::styled(byline(shown), theme.dim_style())
    }

    fn screen_reader_bar(&self) -> String {
        static ANSWERED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new("(?i)answered").expect("static regex"));
        let names: Vec<String> = self
            .questions
            .iter()
            .enumerate()
            .map(|(i, _)| {
                let header = self.header(i).into_owned();
                let header = if header.contains(',') || ANSWERED.is_match(&header) { serde_json::to_string(&header).unwrap_or(header) } else { header };
                if self.answered(i) { format!("{header} (answered)") } else { header }
            })
            .collect();
        format!("{}: {}", if self.questions.len() == 1 { "Question" } else { "Questions" }, names.join(", "))
    }

    fn tab_rows(&self, width: usize, theme: &Theme, screen_reader: bool) -> Vec<Line<'static>> {
        if screen_reader {
            return wrap_line(vec![(self.screen_reader_bar(), Style::default())], Vec::new(), width);
        }
        vec![self.tab_bar(width, theme)]
    }

    fn tab_bar(&self, width: usize, theme: &Theme) -> Line<'static> {
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let mut spans = vec![Span::styled("Ask", bold)];
        if self.questions.len() == 1 {
            spans.push(Span::styled(" · ", theme.dim_style()));
            spans.push(Span::raw(truncate(&self.header(0), width.saturating_sub(6))));
        } else {
            let chip = bold.add_modifier(Modifier::REVERSED);
            let count = self.questions.len();
            let mut spare = width.saturating_sub(3 + "  Submit ".width());
            for i in 0..count {
                let check = if self.answered(i) { " ✔" } else { "" };
                let cap = spare / (count - i);
                let header = truncate(&self.header(i), cap.saturating_sub(3 + check.width()));
                let label = format!(" {header}{check} ");
                spare = spare.saturating_sub(1 + label.width());
                spans.push(Span::raw(" "));
                spans.push(Span::styled(label, if i == self.tab { chip } else { Style::default() }));
            }
            spans.push(Span::raw(" "));
            spans.push(Span::styled(" Submit ", if self.in_review() { chip } else { Style::default() }));
        }
        Line::from(spans)
    }

    fn header(&self, index: usize) -> std::borrow::Cow<'_, str> {
        let header = &self.questions[index].header;
        if header.is_empty() { format!("Q{}", index + 1).into() } else { header.as_str().into() }
    }

    fn review_rows(&self, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let mut out = Vec::new();
        let title = Style::default().add_modifier(Modifier::BOLD);
        let header_width = (0..self.questions.len()).map(|i| self.header(i).width()).max().unwrap_or(0).min(width / 2);
        for (i, q) in self.questions.iter().enumerate() {
            let header = truncate(&self.header(i), header_width);
            let prefix = vec![Span::styled(format!("{header}:"), title), Span::raw(" ".repeat(header_width - header.width() + 2))];
            let answer = self.answers.get(&q.text).and_then(Value::as_str).filter(|text| !text.is_empty());
            let style = if answer.is_some() { Style::default() } else { theme.dim_style() };
            out.extend(wrap_line(vec![(answer.unwrap_or("Not answered").to_string(), style)], prefix, width));
        }
        out.push(Line::default());
        for (i, label) in ["Submit answers", "Cancel"].into_iter().enumerate() {
            let focused = self.review_cursor == i;
            let mut prefix = if focused {
                vec![Span::styled("❯", Style::default().fg(theme.suggestion)), Span::raw(" ")]
            } else {
                vec![Span::raw("  ")]
            };
            prefix.push(Span::styled(format!("{}. ", i + 1), theme.dim_style()));
            let style = if focused { Style::default().fg(theme.suggestion) } else { Style::default() };
            let mut rows = wrap_line(vec![(label.to_string(), style)], prefix, width);
            let to = super::hit::presses(KeyCode::Down, usize::from(!focused));
            super::hit::tag_rows(&mut rows, &super::hit::Target::option("ask-review", [to, super::hit::presses(KeyCode::Enter, 1)].concat()), 0, width);
            out.extend(rows);
        }
        out
    }
}

pub(super) fn transcript_lines(
    input: &Value,
    answers: Option<&Value>,
    width: u16,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let width = width.max(1) as usize;
    let dim = theme.dim_style();
    let questions = || input.get("questions").and_then(Value::as_array).cloned().unwrap_or_default();
    let (heading, items): (&str, Vec<String>) = match answers {
        Some(answers) => {
            let entries = answers.as_object().cloned().unwrap_or_default();
            if entries.is_empty() {
                return Vec::new();
            }
            let items = entries
                .iter()
                .map(|(q, a)| format!("· {q} → {}", answer_text(a)))
                .collect();
            ("Answered MikMik's questions:", items)
        }
        None => {
            let items = questions()
                .iter()
                .map(|q| {
                    let text = q.get("question").and_then(Value::as_str).unwrap_or("");
                    let labels: Vec<&str> = q
                        .get("options")
                        .and_then(Value::as_array)
                        .map(|opts| {
                            opts.iter()
                                .map(|o| o.get("label").and_then(Value::as_str).unwrap_or(""))
                                .collect()
                        })
                        .unwrap_or_default();
                    format!("· {text} ({})", labels.join(" / "))
                })
                .collect();
            ("Declined to answer MikMik's questions:", items)
        }
    };
    if super::panel::lists_read_by_number() {
        let mut out = vec![Line::from(heading)];
        out.extend(items.into_iter().map(Line::from));
        return out;
    }
    let mut out = vec![Line::from("")];
    out.extend(wrap_line(
        vec![(heading.to_string(), Style::default())],
        vec![Span::styled("⏺", dim), Span::raw(" ")],
        width,
    ));
    for (i, item) in items.into_iter().enumerate() {
        let prefix = if i == 0 { Span::styled("  ⎿ \u{a0}", dim) } else { Span::raw("     ") };
        out.extend(wrap_line(vec![(item, dim)], vec![prefix], width));
    }
    out
}

fn answer_text(answer: &Value) -> String {
    match answer {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string))
            .collect::<Vec<_>>()
            .join(", "),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

pub(super) fn inverse_text(theme: &Theme) -> Color {
    match theme.text {
        Color::Black => Color::Gray,
        Color::White => Color::Black,
        Color::Indexed(16) => Color::Indexed(231),
        Color::Rgb(0, 0, 0) => Color::Rgb(255, 255, 255),
        Color::Rgb(_, _, _) => Color::Rgb(0, 0, 0),
        _ => Color::Indexed(16),
    }
}

fn truncate(text: &str, cap: usize) -> String {
    if text.width() <= cap {
        return text.to_string();
    }
    if cap == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    for grapheme in bun_width::graphemes::graphemes(text) {
        let w = bun_width::width(grapheme);
        if used + w > cap - 1 {
            break;
        }
        out.push_str(grapheme);
        used += w;
    }
    out.push('…');
    out
}

fn wrap_line(segs: Vec<(String, Style)>, prefix: Vec<Span<'static>>, width: usize) -> Vec<Line<'static>> {
    let indent: usize = prefix.iter().map(|s| s.content.width()).sum();
    let avail = width.saturating_sub(indent).max(1);
    let cells: Vec<(char, Style)> = segs
        .iter()
        .flat_map(|(text, style)| text.chars().map(move |c| (c, *style)))
        .collect();
    let is_space = |cell: &(char, Style)| cell.0 == ' ' && !cell.1.add_modifier.contains(Modifier::REVERSED);
    let cw = |cell: &(char, Style)| cell.0.width().unwrap_or(0);

    let mut tokens: Vec<(bool, Vec<(char, Style)>)> = Vec::new();
    for cell in cells {
        let space = is_space(&cell);
        match tokens.last_mut() {
            Some((s, run)) if *s == space => run.push(cell),
            _ => tokens.push((space, vec![cell])),
        }
    }

    let mut rows: Vec<Vec<(char, Style)>> = vec![Vec::new()];
    let mut row_w = 0usize;
    let mut pending: Vec<(char, Style)> = Vec::new();
    for (space, run) in tokens {
        if space {
            if rows.last().is_some_and(Vec::is_empty) && rows.len() == 1 {
                row_w += run.iter().map(cw).sum::<usize>();
                rows.last_mut().unwrap().extend(run);
            } else {
                pending = run;
            }
            continue;
        }
        let word_w: usize = run.iter().map(cw).sum();
        let gap_w: usize = pending.iter().map(cw).sum();
        if row_w > 0 {
            // wrap-ansi starts an overlong word on the current row when that
            // costs no extra break.
            let start_here = if row_w + gap_w + word_w <= avail {
                true
            } else if word_w > avail {
                let remaining = avail.saturating_sub(row_w + gap_w);
                remaining > 0 && (word_w - 1) / avail >= 1 + (word_w - remaining - 1) / avail
            } else {
                false
            };
            if start_here {
                rows.last_mut().unwrap().extend(pending.drain(..));
                row_w += gap_w;
            } else {
                rows.push(Vec::new());
                row_w = 0;
            }
        }
        pending.clear();
        for cell in run {
            let w = cw(&cell);
            if row_w + w > avail && row_w > 0 {
                rows.push(Vec::new());
                row_w = 0;
            }
            rows.last_mut().unwrap().push(cell);
            row_w += w;
        }
    }

    rows.into_iter()
        .enumerate()
        .map(|(i, row)| {
            let mut spans: Vec<Span<'static>> =
                if i == 0 { prefix.clone() } else if indent > 0 { vec![Span::raw(" ".repeat(indent))] } else { Vec::new() };
            let mut run = String::new();
            let mut style: Option<Style> = None;
            for (c, s) in row {
                if style != Some(s) {
                    if let Some(prev) = style {
                        spans.push(Span::styled(std::mem::take(&mut run), prev));
                    }
                    style = Some(s);
                }
                run.push(c);
            }
            if let Some(prev) = style {
                spans.push(Span::styled(run, prev));
            }
            Line::from(spans)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn theme() -> Theme {
        Theme::for_name_with_color_level("dark", 2)
    }

    fn ask_one() -> Value {
        json!({"questions": [{"question": "Which color do you want?", "header": "Color", "options": [
            {"label": "Red", "description": "Warm color"},
            {"label": "Blue", "description": "Cool color"}], "multiSelect": false}]})
    }

    fn ask_multi() -> Value {
        json!({"questions": [{"question": "Which toppings do you want?", "header": "Toppings", "options": [
            {"label": "Cheese", "description": "Melted mozzarella"},
            {"label": "Olives", "description": "Black olives"},
            {"label": "Basil", "description": "Fresh leaves"}], "multiSelect": true}]})
    }

    fn ask_two() -> Value {
        json!({"questions": [
            {"question": "Which color do you want?", "header": "Color", "options": [
                {"label": "Red", "description": "Warm color"},
                {"label": "Blue", "description": "Cool color"}], "multiSelect": false},
            {"question": "Which size do you want?", "header": "Size", "options": [
                {"label": "Small", "description": "Compact"},
                {"label": "Large", "description": "Roomy"}], "multiSelect": false}]})
    }

    fn plain(lines: &[Line<'static>]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>().trim_end().to_string())
            .collect()
    }

    fn expect(rows: &str, width: usize) -> Vec<String> {
        rows.lines()
            .map(|r| match r {
                "RULE" => "─".repeat(width),
                "" => String::new(),
                _ => format!("  {r}"),
            })
            .collect()
    }

    fn render(d: &AskDialog, width: u16) -> Vec<String> {
        plain(&d.lines(width, &theme()))
    }

    fn press(d: &mut AskDialog, code: KeyCode) -> Option<AskOutcome> {
        d.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn type_text(d: &mut AskDialog, text: &str) {
        for c in text.chars() {
            assert!(press(d, KeyCode::Char(c)).is_none());
        }
    }

    fn answers_of(outcome: Option<AskOutcome>) -> Value {
        match outcome {
            Some(AskOutcome::Answer(v)) => {
                assert_eq!(v["annotations"], json!({}));
                v["answers"].clone()
            }
            Some(AskOutcome::Draft(text)) => panic!("draft {text}"),
            Some(AskOutcome::Cancel) => panic!("cancel"),
            None => panic!("still open"),
        }
    }

    const ONE: &str = "RULE
Ask · Color

Which color do you want?
❯ 1. Red
     Warm color
  2. Blue
     Cool color
  3. Type something else

↑/↓ to navigate · enter to select · esc to cancel";

    const MULTI: &str = "RULE
Ask · Toppings

Which toppings do you want?
❯ 1. [ ] Cheese
         Melted mozzarella
  2. [ ] Olives
         Black olives
  3. [ ] Basil
         Fresh leaves
  4. [ ] Type something else
     Submit

↑/↓ to navigate · space to toggle · esc to cancel";

    const TWO: &str = "RULE
Ask  Color   Size   Submit

Which color do you want?
❯ 1. Red
     Warm color
  2. Blue
     Cool color
  3. Type something else

↑/↓ to navigate · ←/→ to switch · enter to select · esc to cancel";

    #[test]
    fn ask_initial_screens_match_captures() {
        for width in [80u16, 60] {
            let w = width as usize;
            let d = AskDialog::new(&ask_one()).unwrap();
            assert_eq!(render(&d, width), expect(ONE, w));
            let d = AskDialog::new(&ask_multi()).unwrap();
            assert_eq!(render(&d, width), expect(MULTI, w));
            let d = AskDialog::new(&ask_two()).unwrap();
            let expected = if w == 60 { TWO.replace("↑/↓ to navigate · ", "") } else { TWO.into() };
            assert_eq!(render(&d, width), expect(&expected, w));
        }
    }

    #[test]
    fn only_the_active_question_or_submit_tab_is_reversed() {
        let mut dialog = AskDialog::new(&ask_two()).unwrap();
        for (i, label) in ["Color", "Size", "Submit"].into_iter().enumerate() {
            dialog.tab = i;
            let bar = dialog.tab_bar(80, &theme());
            let mut selected = bar.spans.iter().filter(|span| span.style.add_modifier.contains(Modifier::REVERSED));
            let chip = selected.next().unwrap();
            assert_eq!(chip.content.trim(), label);
            assert!(chip.style.add_modifier.contains(Modifier::BOLD));
            assert!(selected.next().is_none());
        }
    }

    #[test]
    fn reader_waits_for_enter_and_esc_returns_from_other_to_numbers() {
        let mut d = AskDialog::new(&ask_one()).unwrap();
        super::super::panel::set_screen_reader(Some(true));
        type_text(&mut d, "3");
        assert!(press(&mut d, KeyCode::Enter).is_none());
        type_text(&mut d, "violet");
        assert!(press(&mut d, KeyCode::Esc).is_none());
        type_text(&mut d, "2");
        let lines = plain(&d.lines(100, &theme()));
        let answer = press(&mut d, KeyCode::Enter);
        let mut multi = AskDialog::new(&ask_multi()).unwrap();
        type_text(&mut multi, "1, 3");
        let many = press(&mut multi, KeyCode::Enter);
        super::super::panel::set_screen_reader(None);
        assert_eq!(lines[2], "1. Red — Warm color");
        assert!(lines.last().unwrap().ends_with("cancel: 2"));
        assert_eq!(answers_of(answer), json!({"Which color do you want?": "Blue"}));
        assert_eq!(answers_of(many), json!({"Which toppings do you want?": "Cheese, Basil"}));
    }

    #[test]
    fn ask_one_digit_submits() {
        let mut d = AskDialog::new(&ask_one()).unwrap();
        let answers = answers_of(press(&mut d, KeyCode::Char('2')));
        assert_eq!(answers, json!({"Which color do you want?": "Blue"}));
    }

    #[test]
    fn ask_one_down_and_enter() {
        let mut d = AskDialog::new(&ask_one()).unwrap();
        press(&mut d, KeyCode::Down);
        let rows = "RULE
Ask · Color

Which color do you want?
  1. Red
     Warm color
❯ 2. Blue
     Cool color
  3. Type something else

↑/↓ to navigate · enter to select · esc to cancel";
        assert_eq!(render(&d, 80), expect(rows, 80));
        assert_eq!(answers_of(press(&mut d, KeyCode::Enter)), json!({"Which color do you want?": "Blue"}));
    }

    #[test]
    fn ask_one_type_something() {
        let mut d = AskDialog::new(&ask_one()).unwrap();
        press(&mut d, KeyCode::Down);
        press(&mut d, KeyCode::Down);
        let y1 = "RULE
Ask · Color

Which color do you want?
  1. Red
     Warm color
  2. Blue
     Cool color
❯ 3. Type something else

↑/↓ to navigate · enter to submit · ctrl+g to edit in Vim · esc to cancel";
        let hint = super::super::editor_hint();
        let shown = hint.as_ref().map(|hint| format!("{hint} · ")).unwrap_or_default();
        let fix = |s: &str| s.replace("ctrl+g to edit in Vim · ", &shown);
        assert_eq!(render(&d, 80), expect(&fix(y1), 80));
        let lines = d.lines(80, &theme());
        let spans = &lines[8].spans[1..];
        assert_eq!(spans[2].content, "3. ");
        assert_eq!(spans[3].content, "T");
        assert!(spans[3].style.add_modifier.contains(Modifier::REVERSED));
        let text: String = spans.iter().map(|span| span.content.as_ref()).collect();
        assert!(text.contains("ype something else"), "{text}");
        let word = spans.iter().find(|span| span.content.contains("ype")).unwrap();
        assert!(word.style.add_modifier.contains(Modifier::DIM));

        type_text(&mut d, "Green");
        let y2 = "RULE
Ask · Color

Which color do you want?
  1. Red
     Warm color
  2. Blue
     Cool color
❯ 3. Green

↑/↓ to navigate · enter to submit · ctrl+g to edit in Vim · esc to cancel";
        assert_eq!(render(&d, 80), expect(&fix(y2), 80));
        let y2_60 = "RULE
Ask · Color

Which color do you want?
  1. Red
     Warm color
  2. Blue
     Cool color
❯ 3. Green

enter to submit · ctrl+g to edit in Vim · esc to cancel";
        if hint.as_deref() == Some("ctrl+g to edit in Vim") {
            assert_eq!(render(&d, 60), expect(y2_60, 60));
        }
        let lines = d.lines(80, &theme());
        let caret = lines[8].spans.last().unwrap();
        assert_eq!(caret.content, " ");
        assert!(caret.style.add_modifier.contains(Modifier::REVERSED));
        assert_eq!(answers_of(press(&mut d, KeyCode::Enter)), json!({"Which color do you want?": "Green"}));
    }

    #[test]
    fn the_free_text_row_is_the_last_row_and_nothing_follows_it() {
        let mut d = AskDialog::new(&ask_one()).unwrap();
        for _ in 0..5 {
            press(&mut d, KeyCode::Down);
        }
        let rows = render(&d, 80);
        assert_eq!(rows[8], "  ❯ 3. Type something else");
        assert!(!rows.iter().any(|row| row.contains("Chat about this")), "{rows:#?}");
        let mut d = AskDialog::new(&ask_one()).unwrap();
        assert!(press(&mut d, KeyCode::Char('4')).is_none(), "no fourth row to pick");
        assert_eq!((d.states[0].cursor, d.states[0].text.as_str()), (0, ""));
        assert!(matches!(press(&mut d, KeyCode::Esc), Some(AskOutcome::Cancel)));
    }

    #[test]
    fn dictated_key_names_and_digits_answer_as_text() {
        let mut d = AskDialog::new(&ask_one()).unwrap();
        d.paste("2 down escape");
        press(&mut d, KeyCode::Left);
        d.paste("緑");
        assert_eq!(answers_of(press(&mut d, KeyCode::Enter)), json!({"Which color do you want?":"2 down escap緑e"}));
    }

    #[test]
    fn typing_on_an_option_answers_in_your_own_words() {
        let mut d = AskDialog::new(&ask_one()).unwrap();
        press(&mut d, KeyCode::Down);
        type_text(&mut d, "Teal");
        assert_eq!(d.states[0].cursor, 2, "the words land in the free-text row");
        assert_eq!(render(&d, 80)[8], "  ❯ 3. Teal");
        assert_eq!(answers_of(press(&mut d, KeyCode::Enter)), json!({"Which color do you want?": "Teal"}));

        let mut d = AskDialog::new(&ask_one()).unwrap();
        assert_eq!(answers_of(press(&mut d, KeyCode::Char('2'))), json!({"Which color do you want?": "Blue"}), "digits still pick");

        let mut d = AskDialog::new(&ask_multi()).unwrap();
        press(&mut d, KeyCode::Char(' '));
        type_text(&mut d, "Ham");
        assert_eq!(d.states[0].cursor, 3);
        assert!(d.states[0].checked[0] && d.states[0].other_checked);
        assert_eq!(d.answers["Which toppings do you want?"], json!("Cheese, Ham"));
    }

    #[test]
    fn escape_moves_what_was_typed_to_the_prompt() {
        let mut d = AskDialog::new(&ask_two()).unwrap();
        type_text(&mut d, "abc");
        match press(&mut d, KeyCode::Esc) {
            Some(AskOutcome::Draft(text)) => assert_eq!(text, "abc"),
            _ => panic!("expected the typed words"),
        }
        let mut d = AskDialog::new(&ask_one()).unwrap();
        press(&mut d, KeyCode::Down);
        press(&mut d, KeyCode::Down);
        type_text(&mut d, "  ");
        assert!(matches!(press(&mut d, KeyCode::Esc), Some(AskOutcome::Cancel)), "blank words cancel");
        let outcome = AskOutcome::Draft("abc".into());
        assert_eq!(outcome.draft(), Some("abc"));
        match decision(outcome) {
            super::super::permission_dialog::KeyOutcome::Decided { response: crate::agent::PermissionResponse::Deny { feedback }, stops, .. } => {
                assert_eq!(feedback, None, "the question is not answered");
                assert!(stops);
            }
            _ => panic!("expected a refusal"),
        }
    }

    fn multi_rows(marks: [&str; 3], cursor: usize, other: &str) -> String {
        let p = |row: usize| if row == cursor { "❯" } else { " " };
        let footer = match cursor {
            3 => "↑/↓ to navigate · enter to confirm · ctrl+g to edit in Vim · esc to cancel",
            4 => "↑/↓ to navigate · enter to confirm · esc to cancel",
            _ => "↑/↓ to navigate · space to toggle · esc to cancel",
        };
        format!(
            "RULE
Ask · Toppings

Which toppings do you want?
{} 1. [{}] Cheese
         Melted mozzarella
{} 2. [{}] Olives
         Black olives
{} 3. [{}] Basil
         Fresh leaves
{} 4. {other}
{}    Submit

{footer}",
            p(0), marks[0], p(1), marks[1], p(2), marks[2], p(3), p(4)
        )
    }

    fn vim(rows: String) -> String {
        let shown = super::super::editor_hint().map(|hint| format!("{hint} · ")).unwrap_or_default();
        rows.replace("ctrl+g to edit in Vim · ", &shown)
    }

    #[test]
    fn ask_multi_toggle_and_submit() {
        let mut d = AskDialog::new(&ask_multi()).unwrap();
        let unset = "[ ] Type something else";
        press(&mut d, KeyCode::Enter);
        assert_eq!(render(&d, 80), expect(&multi_rows(["✔", " ", " "], 0, unset), 80));
        press(&mut d, KeyCode::Down);
        press(&mut d, KeyCode::Char(' '));
        assert_eq!(render(&d, 80), expect(&multi_rows(["✔", "✔", " "], 1, unset), 80));
        press(&mut d, KeyCode::Down);
        assert_eq!(render(&d, 80), expect(&multi_rows(["✔", "✔", " "], 2, unset), 80));
        press(&mut d, KeyCode::Down);
        assert_eq!(render(&d, 80), expect(&vim(multi_rows(["✔", "✔", " "], 3, unset)), 80));
        press(&mut d, KeyCode::Down);
        assert_eq!(render(&d, 80), expect(&vim(multi_rows(["✔", "✔", " "], 4, unset)), 80));
        press(&mut d, KeyCode::Down);
        assert_eq!(render(&d, 80), expect(&vim(multi_rows(["✔", "✔", " "], 4, unset)), 80), "Submit is the last row");
        press(&mut d, KeyCode::Up);
        assert_eq!(render(&d, 80), expect(&vim(multi_rows(["✔", "✔", " "], 3, unset)), 80));
        press(&mut d, KeyCode::Down);
        assert_eq!(answers_of(press(&mut d, KeyCode::Enter)), json!({"Which toppings do you want?": "Cheese, Olives"}));
    }

    #[test]
    fn ask_multi_digits_toggle_in_place() {
        let mut d = AskDialog::new(&ask_multi()).unwrap();
        let unset = "[ ] Type something else";
        press(&mut d, KeyCode::Char('2'));
        assert_eq!(render(&d, 80), expect(&multi_rows([" ", "✔", " "], 0, unset), 80));
        press(&mut d, KeyCode::Char('3'));
        assert_eq!(render(&d, 80), expect(&multi_rows([" ", "✔", "✔"], 0, unset), 80));
        press(&mut d, KeyCode::Char('2'));
        assert_eq!(render(&d, 80), expect(&multi_rows([" ", " ", "✔"], 0, unset), 80));
        press(&mut d, KeyCode::Char('3'));
        assert_eq!(render(&d, 80), expect(&multi_rows([" ", " ", " "], 0, unset), 80));
    }

    #[test]
    fn full_width_digits_and_the_ideographic_space_pick_and_toggle() {
        let mut d = AskDialog::new(&ask_one()).unwrap();
        assert_eq!(answers_of(press(&mut d, KeyCode::Char('\u{ff12}'))), json!({"Which color do you want?": "Blue"}));
        let mut d = AskDialog::new(&ask_multi()).unwrap();
        let unset = "[ ] Type something else";
        press(&mut d, KeyCode::Char('\u{ff13}'));
        assert_eq!(render(&d, 80), expect(&multi_rows([" ", " ", "✔"], 0, unset), 80));
        press(&mut d, KeyCode::Char('\u{3000}'));
        assert_eq!(render(&d, 80), expect(&multi_rows(["✔", " ", "✔"], 0, unset), 80));
    }

    #[test]
    fn ask_multi_free_text() {
        let mut d = AskDialog::new(&ask_multi()).unwrap();
        for _ in 0..3 {
            press(&mut d, KeyCode::Down);
        }
        type_text(&mut d, "Pepper");
        assert_eq!(render(&d, 80), expect(&vim(multi_rows([" ", " ", " "], 3, "[✔] Pepper")), 80));
        press(&mut d, KeyCode::Enter);
        assert_eq!(render(&d, 80), expect(&multi_rows([" ", " ", " "], 4, "[✔] Pepper"), 80));
        assert_eq!(answers_of(press(&mut d, KeyCode::Enter)), json!({"Which toppings do you want?": "Pepper"}));

        let mut d = AskDialog::new(&ask_multi()).unwrap();
        press(&mut d, KeyCode::Up);
        press(&mut d, KeyCode::Enter);
        press(&mut d, KeyCode::Enter);
        assert!(render(&d, 80).contains(&"  Toppings:  Not answered".to_string()));
        assert_eq!(answers_of(press(&mut d, KeyCode::Enter)), json!({}));

        let mut d = AskDialog::new(&ask_multi()).unwrap();
        press(&mut d, KeyCode::Char('1'));
        for _ in 0..3 {
            press(&mut d, KeyCode::Down);
        }
        type_text(&mut d, "Pepper");
        press(&mut d, KeyCode::Down);
        assert_eq!(answers_of(press(&mut d, KeyCode::Enter)), json!({"Which toppings do you want?": "Cheese, Pepper"}));
    }

    #[test]
    fn ctrl_g_hands_the_free_text_to_the_editor_and_takes_its_answer() {
        let ctrl_g = KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL);
        let mut d = AskDialog::new(&ask_multi()).unwrap();
        assert!(d.key(ctrl_g).is_none());
        assert_eq!(d.take_edit(), None, "an option row has no field to edit");
        for _ in 0..3 {
            press(&mut d, KeyCode::Down);
        }
        type_text(&mut d, "Pep");
        assert!(d.key(ctrl_g).is_none());
        assert_eq!(d.states[0].text, "Pep", "ctrl+g types nothing");
        assert_eq!(d.take_edit().as_deref(), Some("Pep"));
        assert_eq!(d.take_edit(), None, "one hand-off per press");
        d.finish_edit("Pepper flakes".to_string());
        assert_eq!(d.states[0].caret, "Pepper flakes".chars().count());
        assert!(d.states[0].other_checked);
        assert_eq!(d.answers["Which toppings do you want?"], json!("Pepper flakes"));
        press(&mut d, KeyCode::Char('!'));
        assert_eq!(d.states[0].text, "Pepper flakes!", "typing continues at the end");
    }

    #[test]
    fn an_idle_dialog_counts_down_then_answers_with_what_was_chosen() {
        use std::time::{Duration, Instant};
        let start = Instant::now();
        let mut d = AskDialog::new(&ask_two()).unwrap();
        d.afk = super::super::ask_afk::AfkTimer::from_parts(start, Some("60s"), None, None, false);
        assert!(press(&mut d, KeyCode::Char('1')).is_none(), "the first answer opens the second tab");
        assert!(d.poll_afk(start + Duration::from_secs(41), start, Some(false)).is_none());
        let rows = render(&d, 60);
        assert_eq!(rows.last().map(String::as_str), Some(format!("{}auto-continue in 19s · any key to stay", " ".repeat(22)).as_str()));
        let Some(AskOutcome::Answer(input)) = d.poll_afk(start + Duration::from_secs(60), start, Some(false)) else {
            panic!("the timeout answers");
        };
        assert_eq!(input["answers"], json!({"Which color do you want?": "Red"}));
        assert_eq!(input["afkTimeoutMs"], json!(60_000));
        assert_eq!(input["questions"], ask_two()["questions"]);
    }

    #[test]
    fn a_screen_reader_hears_the_questions_as_one_plain_sentence() {
        let mut d = AskDialog::new(&ask_two()).unwrap();
        assert_eq!(plain(&d.tab_rows(80, &theme(), true)), vec!["Questions: Color, Size"]);
        assert!(press(&mut d, KeyCode::Enter).is_none());
        let rows = d.tab_rows(80, &theme(), true);
        assert_eq!(plain(&rows), vec!["Questions: Color (answered), Size"]);
        assert!(rows.iter().flat_map(|row| row.spans.iter()).all(|span| span.style == Style::default()));
        let mut odd = ask_two();
        odd["questions"][1]["header"] = json!("Size, fit");
        odd["questions"][0]["header"] = json!("");
        let d = AskDialog::new(&odd).unwrap();
        assert_eq!(d.screen_reader_bar(), "Questions: Q1, \"Size, fit\"");
        let one = AskDialog::new(&ask_one()).unwrap();
        assert!(one.screen_reader_bar().starts_with("Question: "));
    }

    #[test]
    fn ask_two_questions_review() {
        let mut d = AskDialog::new(&ask_two()).unwrap();
        assert!(press(&mut d, KeyCode::Enter).is_none());
        let t2 = "RULE
Ask  Color ✔   Size   Submit

Which size do you want?
❯ 1. Small
     Compact
  2. Large
     Roomy
  3. Type something else

↑/↓ to navigate · ←/→ to switch · enter to select · esc to cancel";
        for width in [80u16, 60] {
            let expected = if width == 60 { t2.replace("↑/↓ to navigate · ", "") } else { t2.into() };
            assert_eq!(render(&d, width), expect(&expected, width as usize));
        }
        assert!(press(&mut d, KeyCode::Enter).is_none());
        let t3 = "RULE
Ask  Color ✔   Size ✔   Submit

Color:  Red
Size:   Small

❯ 1. Submit answers
  2. Cancel

↑/↓ to navigate · ←/→ to switch · enter to select · esc to cancel";
        for width in [80u16, 60] {
            let expected = if width == 60 { t3.replace("↑/↓ to navigate · ", "") } else { t3.into() };
            assert_eq!(render(&d, width), expect(&expected, width as usize));
        }
        assert_eq!(
            answers_of(press(&mut d, KeyCode::Enter)),
            json!({"Which color do you want?": "Red", "Which size do you want?": "Small"})
        );
    }

    #[test]
    fn ask_two_navigation_and_cancel() {
        let mut d = AskDialog::new(&ask_two()).unwrap();
        press(&mut d, KeyCode::Char('2'));
        assert_eq!(render(&d, 80)[1], "  Ask  Color ✔   Size   Submit");
        assert_eq!(render(&d, 80)[3], "  Which size do you want?");
        press(&mut d, KeyCode::Left);
        let n2 = "RULE
Ask  Color ✔   Size   Submit

Which color do you want?
  1. Red
     Warm color
❯ 2. Blue ✔
     Cool color
  3. Type something else

↑/↓ to navigate · ←/→ to switch · enter to select · esc to cancel";
        assert_eq!(render(&d, 80), expect(n2, 80));
        let lines = d.lines(80, &theme());
        let blue = &lines[6].spans;
        for text in ["Blue", "✔"] {
            assert_eq!(blue.iter().find(|s| s.content == text).unwrap().style.fg, Some(Color::Indexed(114)));
        }
        press(&mut d, KeyCode::Right);
        assert_eq!(render(&d, 80)[3], "  Which size do you want?");
        press(&mut d, KeyCode::Tab);
        let n4 = "RULE
Ask  Color ✔   Size   Submit

Color:  Blue
Size:   Not answered

❯ 1. Submit answers
  2. Cancel

↑/↓ to navigate · ←/→ to switch · enter to select · esc to cancel";
        assert_eq!(render(&d, 80), expect(n4, 80));
        let lines = d.lines(80, &theme());
        assert_eq!(lines[4].spans.last().unwrap().style.fg, Some(Color::Indexed(246)));
        press(&mut d, KeyCode::Up);
        let rows = render(&d, 80);
        assert_eq!(&rows[6..8], ["    1. Submit answers", "  ❯ 2. Cancel"]);
        assert!(matches!(press(&mut d, KeyCode::Enter), Some(AskOutcome::Cancel)));
    }

    #[test]
    fn ask_two_free_text_then_label() {
        let mut d = AskDialog::new(&ask_two()).unwrap();
        press(&mut d, KeyCode::Down);
        press(&mut d, KeyCode::Down);
        type_text(&mut d, "Green");
        press(&mut d, KeyCode::Enter);
        press(&mut d, KeyCode::Char('2'));
        let rows = render(&d, 80);
        assert!(rows.contains(&"  Color:  Green".to_string()) && rows.contains(&"  Size:   Large".to_string()));
        assert_eq!(
            answers_of(press(&mut d, KeyCode::Char('1'))),
            json!({"Which color do you want?": "Green", "Which size do you want?": "Large"})
        );
    }

    #[test]
    fn ask_transcript_rows() {
        let t = theme();
        let rows = plain(&transcript_lines(
            &ask_two(),
            Some(&json!({"Which color do you want?": "Red", "Which size do you want?": "Small"})),
            80,
            &t,
        ));
        assert_eq!(
            rows,
            [
                "",
                "⏺ Answered MikMik's questions:",
                "  ⎿ \u{a0}· Which color do you want? → Red",
                "     · Which size do you want? → Small",
            ]
        );
        let rows = plain(&transcript_lines(&ask_multi(), Some(&json!({"Which toppings do you want?": ""})), 80, &t));
        assert_eq!(rows[2], "  ⎿ \u{a0}· Which toppings do you want? →");
        let lines = transcript_lines(&ask_two(), None, 80, &t);
        assert_eq!(
            plain(&lines),
            [
                "",
                "⏺ Declined to answer MikMik's questions:",
                "  ⎿ \u{a0}· Which color do you want? (Red / Blue)",
                "     · Which size do you want? (Small / Large)",
            ]
        );
        assert_eq!(lines[1].spans[0].style.fg, Some(Color::Indexed(246)));
        assert_eq!(lines[1].spans[1].style, Style::default());
        assert_eq!(lines[1].spans[2].style.fg, None);
        assert_eq!(lines[2].spans[1].style.fg, Some(Color::Indexed(246)));
    }

    #[test]
    fn ask_wrap_breaks_words_and_overlong_words() {
        let rows = plain(&wrap_line(vec![("aaa bbb ccccccccc".into(), Style::default())], vec![Span::raw("> ")], 8));
        assert_eq!(rows, ["> aaa", "  bbb", "  cccccc", "  ccc"]);
    }

    #[test]
    fn option_previews_are_not_drawn_and_the_question_reads_like_any_other() {
        let input = json!({"questions": [{"question": "Which database?", "header": "Database", "options": [
            {"label": "Postgres", "description": "Relational", "preview": "one\n\ntwo"},
            {"label": "SQLite", "description": "Embedded", "preview": "three"}], "multiSelect": false}]});
        let mut d = AskDialog::new(&input).unwrap();
        let rows = render(&d, 110);
        assert_eq!(
            rows,
            expect(
                "RULE
Ask · Database

Which database?
❯ 1. Postgres
     Relational
  2. SQLite
     Embedded
  3. Type something else

↑/↓ to navigate · enter to select · esc to cancel",
                110
            )
        );
        press(&mut d, KeyCode::Down);
        assert_eq!(answers_of(press(&mut d, KeyCode::Enter)), json!({"Which database?": "SQLite"}));
    }

    #[test]
    fn the_fullscreen_slot_keeps_the_tallest_height_the_dialog_drew() {
        let input = json!({"questions": [
            {"question": "Which database?", "header": "Database", "options": [
                {"label": "Postgres", "description": "Relational", "preview": "one\ntwo\nthree\nfour"},
                {"label": "SQLite", "description": "Embedded", "preview": "five"}], "multiSelect": false},
            {"question": "Which features?", "header": "Features", "options": [
                {"label": "Caching", "description": "Redis"}], "multiSelect": true}]});
        let mut d = AskDialog::new(&input).unwrap();
        let classic_first = d.lines(110, &theme()).len();
        super::super::hit::begin(true);
        let first = d.lines(110, &theme());
        assert_eq!(first.len(), classic_first);
        assert!(press(&mut d, KeyCode::Tab).is_none());
        let second = d.lines(110, &theme());
        assert_eq!(second.len(), first.len());
        assert!(second.last().is_some_and(|line| line.width() == 0));
        assert!(press(&mut d, KeyCode::Tab).is_none());
        assert_eq!(d.lines(110, &theme()).len(), first.len());
        super::super::hit::begin(false);
        assert!(press(&mut d, KeyCode::BackTab).is_none());
        assert!(d.lines(110, &theme()).len() < first.len());
    }
}
