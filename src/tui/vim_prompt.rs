use std::ops::Range;
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::text::Span;
use serde_json::Value;

use super::esc_clear::{Press, HINT as ESC_CLEAR_HINT};
use super::vim::{Vim, VimMode, VimOutcome};
use super::{App, InputState};

pub(super) enum PromptKey {
    Done,
    Run { before: Option<InputState>, vim_esc: bool },
}

impl App {
    pub(super) fn load_editor_mode(&mut self) {
        let vim = self
            .editor_setting("editorMode", |value| {
                matches!(value.as_str(), Some("normal" | "vim" | "emacs"))
            })
            .is_some_and(|value| value.as_str() == Some("vim"));
        if vim && !self.vim_enabled {
            self.vim = Vim::new();
            self.esc_clear.disarm();
        }
        self.vim_enabled = vim;
        let remaps = self.editor_setting("vimInsertModeRemaps", Value::is_object);
        self.vim.set_insert_remaps(remaps.as_ref());
    }

    fn editor_setting(&self, key: &str, valid: impl Fn(&Value) -> bool) -> Option<Value> {
        let pick = |source: &Value| source.get(key).filter(|value| valid(value)).cloned();
        let mut found = pick(&self.panel_user);
        for (name, source) in crate::config::settings_sources() {
            let value = match name.as_str() {
                "userSettings" => pick(&self.panel_user),
                "projectSettings" => pick(&self.panel_project),
                "localSettings" => pick(&self.panel_local),
                _ => pick(&source),
            };
            if value.is_some() {
                found = value;
            }
        }
        found.or_else(|| pick(&self.panel_global))
    }

    pub(super) fn status_prefix(&self) -> Option<(Vec<Span<'static>>, usize)> {
        if self.exit_pending() {
            return None;
        }
        if let Some((spans, width)) = self.inline_search_status() {
            return Some((spans, width + 1));
        }
        let indicator = if self.vim_enabled && !self.status_line_hides_vim() { self.vim.mode().indicator()? } else { return None };
        Some((vec![Span::styled(indicator, self.theme.dim_style())], indicator.chars().count() + 1))
    }

    pub(super) fn status_prefix_width(&self) -> usize {
        self.status_prefix().map_or(0, |(_, width)| width)
    }

    pub(super) fn vim_selection(&self) -> Option<Range<usize>> {
        if self.vim_enabled { self.vim.selection(&self.input) } else { None }
    }

    pub(super) fn settle_vim_cursor(&mut self) {
        if !self.vim_enabled || self.vim.mode() != VimMode::Normal {
            return;
        }
        self.input.cursor = self.input.cursor.min(self.input.text.chars().count());
        self.input.snap_paste_cursor();
        let settled = super::vim::normal_cursor(&self.input);
        // Never inside a folded paste: an edit there would drop it.
        let inside_paste = self.input.pastes.iter().any(|paste| paste.start < settled && settled < paste.end);
        if !inside_paste {
            self.input.cursor = settled;
        }
    }

    fn prompt_wrap_width(&self) -> Option<usize> {
        let columns = crossterm::terminal::size().map_or(80, |(columns, _)| columns as usize);
        Some(columns.saturating_sub(4).max(1))
    }

    pub(super) fn paste_into_prompt(&mut self, text: &str) {
        self.esc_clear.disarm();
        if self.history_search_paste(text) {
            return;
        }
        if self.paste_into_settings(text) {
            return;
        }
        if !self.dialog_active() && super::image_paste::intercept(self, text) {
            return;
        }
        self.paste_text_into_prompt(text);
    }

    pub(super) fn paste_text_into_prompt(&mut self, text: &str) {
        let text = self.shell_paste(text);
        let text = text.as_ref();
        let now = Instant::now();
        if !self.vim_enabled {
            let before = self.input.clone();
            self.input.paste(text, &mut self.paste_id);
            super::vim::normalize_input(&mut self.input);
            self.vim.observe_edit(before, &self.input, now);
            return;
        }
        self.vim.set_wrap_width(self.prompt_wrap_width());
        if self.dialog_active() || self.vim.paste(text, &mut self.input, now) == VimOutcome::Editor {
            let before = self.input.clone();
            self.input.paste(text, &mut self.paste_id);
            super::vim::normalize_input(&mut self.input);
            self.vim.observe_edit(before, &self.input, now);
        }
        self.settle_vim_cursor();
    }

    pub(super) fn replace_prompt_input(&mut self, input: InputState) {
        let before = std::mem::replace(&mut self.input, input);
        self.shell_adopt_input();
        self.vim.observe_edit(before, &self.input, Instant::now());
        if self.vim_enabled {
            self.vim.forget_column();
            self.settle_vim_cursor();
        }
    }

    pub(super) fn set_prompt_text(&mut self, text: String) {
        let mut input = self.input.clone();
        input.set(text);
        self.replace_prompt_input(input);
    }

    fn is_session_key(&self, key: KeyEvent) -> bool {
        if matches!(key.code, KeyCode::Esc | KeyCode::PageUp | KeyCode::PageDown | KeyCode::Null) {
            return true;
        }
        self.prompt_key_action(&key).is_some_and(|action| {
            !matches!(
                action.as_str(),
                "history:previous"
                    | "history:next"
                    | "chat:submit"
                    | "chat:newline"
                    | "chat:undo"
                    | "chat:imagePaste"
                    | "voice:pushToTalk"
                    | "autocomplete:accept"
                    | "autocomplete:dismiss"
                    | "autocomplete:previous"
                    | "autocomplete:next"
            )
        })
    }

    fn undo_prompt(&mut self, now: Instant) {
        let before = crate::mods::may_hear("prompt.change").then(|| self.input.text.clone());
        let paste_hint = self.input.paste_hint_at;
        if self.vim.undo(&mut self.input, now) {
            let restored = self.input.pastes.iter().map(|paste| paste.id).max().unwrap_or(0);
            self.paste_id = self.paste_id.max(restored);
            self.vim.forget_column();
            self.input.paste_hint_at = paste_hint;
            self.input.forget_paste_hint();
        }
        self.settle_vim_cursor();
        if let Some(before) = before {
            crate::mods::prompt_box::changed(&before, &self.input.text, self.input.cursor, crate::mods::prompt_box::ChangeOrigin::Undo);
        }
    }

    pub(super) fn route_prompt_key(&mut self, key: KeyEvent) -> PromptKey {
        let now = Instant::now();
        let undo = self.prompt_key_action(&key).as_deref() == Some("chat:undo");
        if !self.vim_enabled {
            if undo {
                self.undo_prompt(now);
                return PromptKey::Done;
            }
            return PromptKey::Run { before: Some(self.input.clone()), vim_esc: false };
        }
        self.vim.set_wrap_width(self.prompt_wrap_width());
        let esc_was_noop = self.vim.mode() == VimMode::Normal && !self.vim.command_pending();
        let outcome = self.vim.handle_key(key, &mut self.input, now);
        if undo {
            self.undo_prompt(now);
            return PromptKey::Done;
        }
        match outcome {
            VimOutcome::Editor => PromptKey::Run { before: Some(self.input.clone()), vim_esc: false },
            VimOutcome::Handled | VimOutcome::Ignored if self.is_session_key(key) => PromptKey::Run {
                before: Some(self.input.clone()),
                vim_esc: key.code == KeyCode::Esc && !esc_was_noop,
            },
            VimOutcome::Handled | VimOutcome::Ignored => PromptKey::Done,
            VimOutcome::HistoryUp | VimOutcome::HistoryDown => {
                let before = self.input.clone();
                self.shell_history_step(outcome == VimOutcome::HistoryUp);
                if crate::mods::may_hear("prompt.change") {
                    crate::mods::prompt_box::changed(&before.text, &self.input.text, self.input.cursor, crate::mods::prompt_box::ChangeOrigin::History);
                }
                self.vim.observe_edit(before, &self.input, now);
                self.vim.forget_column();
                PromptKey::Done
            }
            VimOutcome::ToggleHelp => {
                self.help_menu = !self.help_menu;
                PromptKey::Done
            }
            VimOutcome::HistorySearch => {
                self.open_history_search();
                PromptKey::Done
            }
        }
    }

    pub(super) fn finish_prompt_key(&mut self, key: KeyEvent, before: InputState) {
        let now = Instant::now();
        let newline = match key.code {
            KeyCode::Enter => key.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT),
            KeyCode::Char('j') => key.modifiers.contains(KeyModifiers::CONTROL),
            _ => false,
        };
        let changed = before.text != self.input.text;
        if changed || before.cursor != self.input.cursor {
            self.vim.forget_column();
        }
        if changed && !self.chunk_edit {
            if key.code == KeyCode::Enter && !newline {
                self.vim.clear_undo();
            } else {
                if newline && self.vim_enabled {
                    self.vim.record_insert("\n", "");
                }
                self.vim.observe_key_edit(before, &self.input, now);
            }
        }
        self.settle_vim_cursor();
    }

    pub(super) async fn type_chunk(&mut self, text: &str) -> anyhow::Result<()> {
        let free = !self.dialog_active() && !self.cmd_panel_open();
        if self.vim_enabled && free {
            self.paste_text_into_prompt(text);
            return Ok(());
        }
        let before = (free && !self.vim_enabled).then(|| self.input.clone());
        self.chunk_edit = before.is_some();
        for ch in text.chars() {
            if let Err(error) = self.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)).await {
                self.chunk_edit = false;
                return Err(error);
            }
        }
        self.chunk_edit = false;
        if let Some(before) = before {
            self.vim.observe_key_edit(before, &self.input, Instant::now());
        }
        Ok(())
    }

    pub(super) fn press_escape_clear(&mut self) {
        match self.esc_clear.press(Instant::now()) {
            Press::Arm => self.input.paste_hint_at = None,
            Press::Clear => {
                let cleared = std::mem::replace(&mut self.input, InputState::new());
                self.commit_cleared_draft();
                if cleared.unresolved_history.is_empty() && !cleared.text.trim().is_empty() {
                    self.remember_input_state(&cleared);
                }
                self.hist_idx = None;
                self.history_draft = None;
            }
        }
    }

    pub(super) fn esc_clear_hint(&self) -> Option<&'static str> {
        (!self.vim_enabled
            && !self.input.text.is_empty()
            && !self.streaming
            && !self.dialog_active()
            && self.esc_clear.hint())
        .then_some(ESC_CLEAR_HINT)
    }
}

pub(super) fn is_text_edit_key(key: KeyEvent) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::META);
    match key.code {
        KeyCode::Char('j' | 'u' | 'k') if ctrl => true,
        KeyCode::Char(_) => !ctrl && !alt,
        KeyCode::Backspace | KeyCode::Delete | KeyCode::Tab => true,
        KeyCode::Enter => key.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT),
        _ => false,
    }
}

pub(super) const ESCAPE_WAIT: std::time::Duration = std::time::Duration::from_millis(50);

fn is_bare_escape(event: &crossterm::event::Event) -> bool {
    use crossterm::event::{Event, KeyEventKind};
    matches!(event, Event::Key(key)
        if key.code == KeyCode::Esc && key.modifiers.is_empty() && key.kind == KeyEventKind::Press)
}

pub(super) fn ends_with_bare_escape(batch: &[crossterm::event::Event]) -> bool {
    batch.last().is_some_and(is_bare_escape)
}

pub(super) fn merge_escape_prefix(batch: &mut Vec<crossterm::event::Event>) {
    use crossterm::event::{Event, KeyEventKind};
    let is_bare_esc = is_bare_escape;
    if !batch.iter().any(is_bare_esc) {
        return;
    }
    let mut merged = Vec::with_capacity(batch.len());
    let mut events = std::mem::take(batch).into_iter().peekable();
    while let Some(event) = events.next() {
        if is_bare_esc(&event) {
            if let Some(Event::Key(next)) = events.peek() {
                if matches!(next.code, KeyCode::Char(_))
                    && next.kind == KeyEventKind::Press
                    && !next.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                {
                    let mut key = *next;
                    key.modifiers |= KeyModifiers::ALT;
                    events.next();
                    merged.push(Event::Key(key));
                    continue;
                }
            }
        }
        merged.push(event);
    }
    *batch = merged;
}
