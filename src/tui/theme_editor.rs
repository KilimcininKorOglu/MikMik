use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::markdown::Theme;
use super::misc_panels::wrap;
use super::panel::{self, Choice};
use super::{remove_transient_echo, save_user_setting, syntax_off, App, UiItem};
use crate::keybindings as kb;
use crate::theme_custom::{self, CustomTheme, Source};

pub(super) const NEW_ROW: &str = "";

const LIST_ROWS: usize = 8;
const MIN_LIST_ROWS: usize = 2;

const SWATCH: &str = "\u{2588}\u{2588}";

pub(super) fn choices(custom: &[CustomTheme], with_new: bool) -> Vec<Choice> {
    let mut rows: Vec<Choice> = crate::onboarding::config_theme_labels()
        .iter()
        .map(|(id, label)| Choice { id: (*id).to_string(), label: (*label).to_string(), desc: None, accent: None })
        .collect();
    rows.extend(custom.iter().map(|theme| Choice {
        id: theme.setting(),
        label: theme.name.clone(),
        desc: Some(theme.origin()),
        accent: None,
    }));
    if with_new {
        rows.push(Choice { id: NEW_ROW.to_string(), label: "New custom theme\u{2026}".to_string(), desc: None, accent: None });
    }
    rows
}

pub(super) fn safe_mode_help(saved: &str, standalone: bool) -> String {
    if !theme_custom::disabled() {
        return String::new();
    }
    let what = if standalone { "create or edit them" } else { "load them" };
    let mut text = format!("Custom themes are disabled in safe mode \u{2014} {} to {what}", crate::config::leave_safe_mode());
    if let Some(slug) = theme_custom::slug_of(saved) {
        text.push_str(&format!(". Your saved theme \"{slug}\" is a custom theme; selecting a preset here replaces it"));
    }
    text
}

pub(super) fn label_for(setting: &str) -> String {
    if let Some((_, label)) = crate::onboarding::config_theme_labels().iter().find(|(id, _)| *id == setting) {
        return (*label).to_string();
    }
    theme_custom::for_setting(setting).map_or_else(|| "Dark mode".to_string(), |theme| theme.name)
}

fn picked_text(setting: &str, themes: &[CustomTheme]) -> String {
    match theme_custom::slug_of(setting) {
        Some(slug) => {
            let name = themes.iter().find(|theme| theme.slug == slug).map_or(setting, |theme| theme.name.as_str());
            format!("Using custom theme \"{name}\"")
        }
        None => format!("Theme set to {setting}"),
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct Field {
    text: Vec<char>,
    cursor: usize,
}

impl Field {
    fn new(text: &str) -> Field {
        let text: Vec<char> = text.chars().collect();
        Field { cursor: text.len(), text }
    }

    fn string(&self) -> String {
        self.text.iter().collect()
    }

    fn insert(&mut self, text: &str) {
        let chars: Vec<char> = text.chars().filter(|c| !matches!(c, '\r' | '\n')).collect();
        let count = chars.len();
        self.text.splice(self.cursor..self.cursor, chars);
        self.cursor += count;
    }

    fn key(&mut self, key: &KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Char(c) if !ctrl && !alt => self.insert(&c.to_string()),
            KeyCode::Backspace if self.cursor > 0 => {
                self.cursor -= 1;
                self.text.remove(self.cursor);
            }
            KeyCode::Delete if self.cursor < self.text.len() => {
                self.text.remove(self.cursor);
            }
            KeyCode::Char('d') if ctrl && self.cursor < self.text.len() => {
                self.text.remove(self.cursor);
            }
            KeyCode::Left | KeyCode::Char('b') if (key.code == KeyCode::Left || ctrl) => {
                self.cursor = self.cursor.saturating_sub(1);
            }
            KeyCode::Right | KeyCode::Char('f') if (key.code == KeyCode::Right || ctrl) => {
                self.cursor = (self.cursor + 1).min(self.text.len());
            }
            KeyCode::Home => self.cursor = 0,
            KeyCode::Char('a') if ctrl => self.cursor = 0,
            KeyCode::End => self.cursor = self.text.len(),
            KeyCode::Char('e') if ctrl => self.cursor = self.text.len(),
            KeyCode::Char('u') if ctrl => {
                self.text.drain(..self.cursor);
                self.cursor = 0;
            }
            KeyCode::Char('k') if ctrl => self.text.truncate(self.cursor),
            KeyCode::Char('w') if ctrl => {
                let mut start = self.cursor;
                while start > 0 && self.text[start - 1].is_whitespace() {
                    start -= 1;
                }
                while start > 0 && !self.text[start - 1].is_whitespace() {
                    start -= 1;
                }
                self.text.drain(start..self.cursor);
                self.cursor = start;
            }
            KeyCode::Backspace | KeyCode::Delete | KeyCode::Char('d') => {}
            _ => return false,
        }
        true
    }

    fn spans(&self, placeholder: &str, dim: Style) -> Vec<Span<'static>> {
        let reversed = Style::default().add_modifier(Modifier::REVERSED);
        if self.text.is_empty() {
            let mut chars = placeholder.chars();
            let first = chars.next().map_or(" ".to_string(), |c| c.to_string());
            return vec![Span::styled(first, reversed), Span::styled(chars.collect::<String>(), dim)];
        }
        let head: String = self.text[..self.cursor].iter().collect();
        let (under, tail) = match self.text.get(self.cursor) {
            Some(c) => (c.to_string(), self.text[self.cursor + 1..].iter().collect::<String>()),
            None => (" ".to_string(), String::new()),
        };
        vec![Span::raw(head), Span::styled(under, reversed), Span::raw(tail)]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Step {
    Name,
    Colors,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Stay,
    Back,
    Named,
    Saved,
    Done,
}

pub(super) struct Editor {
    fork: Option<String>,
    step: Step,
    name: Field,
    slug: String,
    base: &'static str,
    overrides: Vec<(String, String)>,
    query: Field,
    focus: usize,
    window: usize,
    editing: Option<&'static str>,
    value: Field,
    refused: Option<(String, String)>,
}

impl Editor {
    pub(super) fn new(initial: Option<&CustomTheme>, default_base: &'static str) -> Editor {
        let fork = initial.filter(|theme| theme.source != Source::User).map(|theme| theme.name.clone());
        let step = if initial.is_some() && fork.is_none() { Step::Colors } else { Step::Name };
        Editor {
            step,
            name: Field::new(initial.map_or("", |theme| theme.name.as_str())),
            slug: if fork.is_some() { String::new() } else { initial.map_or_else(String::new, |theme| theme.slug.clone()) },
            base: initial.map_or(default_base, |theme| theme.base),
            overrides: initial.map_or_else(Vec::new, |theme| theme.overrides.clone()),
            fork,
            query: Field::default(),
            focus: 0,
            window: 0,
            editing: None,
            value: Field::default(),
            refused: None,
        }
    }

    pub(super) fn step(&self) -> Step {
        self.step
    }

    pub(super) fn theme(&self) -> CustomTheme {
        CustomTheme {
            slug: self.slug.clone(),
            name: self.name.string(),
            base: self.base,
            overrides: self.overrides.clone(),
            source: Source::User,
        }
    }

    fn target_slug(&self, themes: &[CustomTheme]) -> String {
        if self.slug.is_empty() { theme_custom::unique_slug(&self.name.string(), themes) } else { self.slug.clone() }
    }

    fn matches(&self) -> Vec<&'static str> {
        let query = self.query.string().to_lowercase();
        let mut keys: Vec<&'static str> = theme_custom::KEYS.to_vec();
        keys.sort_unstable();
        keys.retain(|key| query.is_empty() || key.to_lowercase().contains(&query));
        keys
    }

    fn override_of(&self, key: &str) -> Option<&str> {
        self.overrides.iter().find(|(name, _)| name == key).map(|(_, value)| value.as_str())
    }

    fn preset(&self, key: &str) -> &'static str {
        theme_custom::preset(self.base, key).unwrap_or("")
    }

    fn current(&self, key: &str) -> String {
        self.override_of(key).map_or_else(|| self.preset(key).to_string(), str::to_string)
    }

    fn set(&mut self, key: &str, value: String) {
        match self.overrides.iter_mut().find(|(name, _)| name == key) {
            Some(entry) => entry.1 = value,
            None => self.overrides.push((key.to_string(), value)),
        }
    }

    fn unset(&mut self, key: &str) {
        self.overrides.retain(|(name, _)| name != key);
    }

    pub(super) fn preview(&self) -> Option<(&'static str, Vec<(String, String)>)> {
        if self.step == Step::Name {
            return None;
        }
        let mut overrides = self.overrides.clone();
        if let Some(key) = self.editing {
            let value = self.value.string();
            if theme_custom::valid_color(&value) {
                match overrides.iter_mut().find(|(name, _)| name == key) {
                    Some(entry) => entry.1 = value,
                    None => overrides.push((key.to_string(), value)),
                }
            }
        }
        Some((self.base, overrides))
    }

    fn move_focus(&mut self, delta: isize, count: usize, rows: usize) {
        if count == 0 {
            return;
        }
        let focus = (self.focus as isize + delta).clamp(0, count as isize - 1) as usize;
        self.window = if focus < self.window {
            focus
        } else if focus >= self.window + rows {
            focus + 1 - rows
        } else {
            self.window
        };
        self.focus = focus;
    }

    fn is_cancel(key: &KeyEvent) -> bool {
        match kb::action(key, &["Settings"]).as_deref() {
            Some(action) => action == "confirm:no",
            None => key.code == KeyCode::Esc,
        }
    }

    pub(super) fn key(&mut self, key: KeyEvent, themes: &[CustomTheme], height: usize) -> Outcome {
        match self.step {
            Step::Name => {
                if Self::is_cancel(&key) {
                    return Outcome::Back;
                }
                if key.code == KeyCode::Enter {
                    let name = self.name.string().trim().to_string();
                    if name.is_empty() {
                        return Outcome::Stay;
                    }
                    self.slug = self.target_slug(themes);
                    self.name = Field::new(&name);
                    self.step = Step::Colors;
                    return Outcome::Named;
                }
                self.name.key(&key);
                Outcome::Stay
            }
            Step::Colors if self.editing.is_some() => {
                if Self::is_cancel(&key) {
                    self.editing = None;
                    return Outcome::Stay;
                }
                if key.code == KeyCode::Enter {
                    let value = self.value.string();
                    let Some(token) = self.editing.filter(|_| theme_custom::valid_color(&value)) else {
                        return Outcome::Stay;
                    };
                    if value == self.preset(token) {
                        self.unset(token);
                    } else {
                        self.set(token, value);
                    }
                    self.editing = None;
                    return Outcome::Saved;
                }
                self.value.key(&key);
                Outcome::Stay
            }
            Step::Colors => {
                let matches = self.matches();
                let rows = list_rows(height, matches.len()).1;
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                match key.code {
                    KeyCode::Up => self.move_focus(-1, matches.len(), rows),
                    KeyCode::Char('p') if ctrl => self.move_focus(-1, matches.len(), rows),
                    KeyCode::Down => self.move_focus(1, matches.len(), rows),
                    KeyCode::Char('n') if ctrl => self.move_focus(1, matches.len(), rows),
                    KeyCode::PageUp => self.move_focus(-(rows as isize), matches.len(), rows),
                    KeyCode::PageDown => self.move_focus(rows as isize, matches.len(), rows),
                    KeyCode::Enter => {
                        if let Some(token) = matches.get(self.focus).copied() {
                            self.value = Field::new(&self.current(token));
                            self.editing = Some(token);
                        }
                    }
                    KeyCode::Tab => {
                        if let Some(token) = matches.get(self.focus).copied() {
                            if self.override_of(token).is_some() {
                                self.unset(token);
                                return Outcome::Saved;
                            }
                        }
                    }
                    KeyCode::Esc => return Outcome::Done,
                    _ => {
                        let before = self.query.string();
                        self.query.key(&key);
                        if self.query.string() != before {
                            self.focus = 0;
                            self.window = 0;
                        }
                    }
                }
                Outcome::Stay
            }
        }
    }

    pub(super) fn paste(&mut self, text: &str) {
        match self.step {
            Step::Name => self.name.insert(text),
            Step::Colors if self.editing.is_some() => self.value.insert(text),
            Step::Colors => {
                self.query.insert(text);
                self.focus = 0;
                self.window = 0;
            }
        }
    }

    pub(super) fn lines(&self, width: usize, height: usize, theme: &Theme, themes: &[CustomTheme]) -> Vec<Line<'static>> {
        match (self.step, self.editing) {
            (Step::Name, _) => self.name_lines(width, theme, themes),
            (Step::Colors, Some(token)) => self.color_lines(token, width, theme),
            (Step::Colors, None) => self.list_lines(width, height, theme),
        }
    }

    fn name_lines(&self, width: usize, theme: &Theme, themes: &[CustomTheme]) -> Vec<Line<'static>> {
        let dim = theme.dim_style();
        let title = match &self.fork {
            Some(name) => format!("Fork {name} to your themes"),
            None => "New custom theme".to_string(),
        };
        let mut out = frame(width, &title);
        out.push(Line::from("  Name"));
        let mut input = vec![Span::raw("  "), Span::styled(">", dim), Span::raw(" ")];
        input.extend(self.name.spans("my-theme", dim));
        out.push(Line::from(input));
        let hint = format!(
            "based on {} \u{b7} saved to {}{}{}.json",
            self.base,
            theme_custom::themes_dir().display(),
            std::path::MAIN_SEPARATOR,
            self.target_slug(themes)
        );
        for row in wrap(&hint, width.saturating_sub(4).max(1)) {
            out.push(Line::from(vec![Span::raw("  "), Span::styled(row, dim)]));
        }
        out.push(Line::default());
        let named = !self.name.string().trim().is_empty();
        out.push(guide(named.then_some("continue"), "cancel", dim));
        out
    }

    fn color_lines(&self, token: &'static str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let dim = theme.dim_style();
        let value = self.value.string();
        let valid = theme_custom::valid_color(&value);
        let mut out = frame(width, &self.name.string());
        let shown = if valid { value.as_str() } else { self.preset(token) };
        out.push(Line::from(vec![
            Span::raw("  "),
            swatch(shown, Style::default()),
            Span::raw(" "),
            Span::styled(token.to_string(), Style::default().add_modifier(Modifier::BOLD)),
        ]));
        out.push(Line::from(vec![Span::raw("  "), Span::styled(format!("preset: {}", self.preset(token)), dim)]));
        out.push(Line::default());
        out.push(Line::from("  Color"));
        let mut input = vec![Span::raw("  "), Span::styled(">", dim), Span::raw(" ")];
        input.extend(self.value.spans("#af87ff", dim));
        out.push(Line::from(input));
        for row in wrap("Accepts rgb(r,g,b), #rrggbb, ansi256(n), or ansi:name", width.saturating_sub(4).max(1)) {
            out.push(Line::from(vec![Span::raw("  "), Span::styled(row, dim)]));
        }
        out.push(Line::default());
        out.push(guide(valid.then_some("save"), "go back", dim));
        out
    }

    fn list_lines(&self, width: usize, height: usize, theme: &Theme) -> Vec<Line<'static>> {
        let accent = Style::default().fg(theme.suggestion);
        let dim = theme.dim_style();
        let matches = self.matches();
        let (box_rows, item_rows, more) = list_rows(height, matches.len());
        let mut out = vec![
            Line::from("\u{2500}".repeat(width)),
            Line::from(vec![
                Span::raw("  "),
                Span::styled(format!("{} \u{b7} based on {}", self.name.string(), self.base), Style::default().add_modifier(Modifier::BOLD)),
            ]),
        ];

        let mut field = vec![Span::raw("  "), Span::styled("\u{2315}", accent), Span::raw(" ")];
        field.extend(self.query.spans("Filter color tokens\u{2026}", dim));
        out.push(Line::from(field));

        let mut rows: Vec<Line<'static>> = Vec::new();
        if matches.is_empty() {
            rows.push(Line::from(vec![Span::raw("  "), Span::styled(format!("No colors match \"{}\"", self.query.string()), dim)]));
        } else {
            for (index, token) in matches.iter().enumerate().skip(self.window).take(item_rows) {
                let focused = index == self.focus;
                let mut row = vec![
                    Span::raw("  "),
                    if focused { Span::styled("\u{276f} ", accent) } else { Span::raw("  ") },
                    swatch(&self.current(token), Style::default()),
                    Span::raw(" "),
                    Span::styled(token.to_string(), if focused { accent } else { Style::default() }),
                ];
                if self.override_of(token).is_some() {
                    row.push(Span::styled(" (custom)", dim));
                }
                rows.push(Line::from(row));
            }
        }
        let list_rows_drawn = box_rows - usize::from(more);
        rows.resize(list_rows_drawn, Line::default());
        out.extend(rows);
        if more {
            let above = self.window;
            let below = matches.len().saturating_sub(self.window + item_rows);
            let mut line = vec![Span::raw("  ")];
            if above > 0 {
                line.push(Span::styled(format!("  \u{2191} {above} more "), dim));
            }
            if below > 0 {
                line.push(Span::styled(format!("  \u{2193} {below} more "), dim));
            }
            out.push(Line::from(line));
        }

        let customized = self.overrides.len();
        let label = if customized > 0 {
            format!("{customized} {} customized \u{b7} {}.json", if customized == 1 { "color" } else { "colors" }, self.slug)
        } else {
            format!("editing {}.json", self.slug)
        };
        out.push(Line::from(vec![Span::raw("  "), Span::styled(label, dim)]));

        if let Some(token) = matches.get(self.focus).copied() {
            let current = self.current(token);
            out.push(Line::from(vec![
                Span::raw("  current: "),
                swatch(&current, Style::default()),
                Span::raw(format!(" {current}")),
            ]));
            if self.override_of(token).is_some() {
                let preset = self.preset(token);
                out.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled("preset: ", dim),
                    swatch(preset, Style::default().add_modifier(Modifier::DIM)),
                    Span::styled(format!(" {preset}"), dim),
                ]));
            }
        }

        out.push(Line::default());
        let mut keys = Vec::new();
        if !matches.is_empty() {
            keys.push("\u{2191}/\u{2193} to navigate".to_string());
        }
        keys.push(kb::key_hint("tab", "reset"));
        if !matches.is_empty() {
            keys.push(kb::key_hint("enter", "edit"));
        }
        keys.push(kb::key_hint("escape", "close"));
        out.push(Line::from(vec![Span::raw("  "), Span::styled(kb::byline(&keys), dim)]));
        out
    }
}

fn list_rows(height: usize, count: usize) -> (usize, usize, bool) {
    // The rest of the dialog: rule, title, search line, count line, two
    // preview rows, the gap and the keys.
    let room = height.saturating_sub(8);
    let rows = room.min(LIST_ROWS).max(MIN_LIST_ROWS);
    let more = rows > MIN_LIST_ROWS && count > rows;
    (rows, if more { rows - 1 } else { rows }, more)
}

fn swatch(value: &str, style: Style) -> Span<'static> {
    let style = match Theme::color_value(value) {
        Some(color) => style.fg(color),
        None => style,
    };
    Span::styled(SWATCH, style)
}

fn frame(width: usize, title: &str) -> Vec<Line<'static>> {
    vec![
        Line::from("\u{2500}".repeat(width)),
        Line::from(vec![Span::raw("  "), Span::styled(title.to_string(), Style::default().add_modifier(Modifier::BOLD))]),
        Line::default(),
    ]
}

fn guide(enter: Option<&str>, escape: &str, dim: Style) -> Line<'static> {
    let mut hints = Vec::new();
    if let Some(enter) = enter {
        hints.push(kb::key_hint("enter", enter));
    }
    hints.push(kb::hint("confirm:no", "Settings", "Esc", escape));
    Line::from(vec![Span::raw("  "), Span::styled(kb::byline(&hints), dim)])
}

pub(super) fn picker_lines(picker: &super::ThemePicker, ctx: &panel::Ctx) -> Vec<Line<'static>> {
    match &picker.editor {
        Some(editor) => editor.lines(ctx.width, ctx.height, ctx.theme, &theme_custom::themes()),
        None => panel::theme_picker_lines(&picker.choices, picker.sel, picker.current, &picker.help, &picker.window, &picker.reader, ctx),
    }
}

pub(super) fn preview_palette(picker: &super::ThemePicker) -> Option<Theme> {
    if picker.editor.is_some() {
        return None;
    }
    let selected = picker.choices.get(picker.sel).filter(|choice| !choice.id.is_empty()).map(|choice| choice.id.as_str());
    Some(Theme::for_name(selected.unwrap_or(&picker.saved_name)))
}

static SEEN: AtomicU64 = AtomicU64::new(0);

impl App {
    pub(super) fn open_theme_picker(&mut self, command: &str) {
        self.reload_panel_config();
        let choices = choices(&theme_custom::themes(), !theme_custom::disabled());
        let current = choices.iter().position(|choice| choice.id == self.theme_name);
        self.theme_picker = Some(super::ThemePicker {
            sel: current.unwrap_or(0),
            current: current.unwrap_or(usize::MAX),
            command: command.to_string(),
            changed: false,
            saved: self.theme.clone(),
            saved_name: self.theme_name.clone(),
            help: safe_mode_help(&self.theme_name, true),
            choices,
            editor: None,
            window: Default::default(),
            reader: Default::default(),
        });
        self.repin();
    }

    pub(super) fn handle_theme_picker_key(&mut self, key: KeyEvent) -> bool {
        use serde_json::json;
        let Some(picker) = self.theme_picker.as_ref() else {
            return false;
        };
        if picker.editor.is_some() {
            self.theme_editor_key(key);
            return true;
        }
        let count = picker.choices.len();
        let mut sel = picker.sel;
        let mut moved = false;
        let mut toggle = false;
        let mut commit = false;
        let mut cancel = false;
        let mut edit = false;
        match super::dialog_guide::press(&key, "theme") {
            Some(false) => return true,
            Some(true) => cancel = true,
            None => {}
        }
        if !cancel && panel::screen_reader_mode() {
            let picker = self.theme_picker.as_mut().unwrap();
            match picker.reader.key(key, count, false, &|_| false) {
                (panel::ReaderKey::Submit, Some(at)) => {
                    picker.sel = at;
                    self.preview_theme();
                    commit = true;
                }
                (panel::ReaderKey::Cancel, _) => cancel = true,
                (panel::ReaderKey::Pass, _) => {}
                _ => return true,
            }
            sel = self.theme_picker.as_ref().unwrap().sel;
        }
        let action = if commit || cancel { None } else { kb::action(&key, &["ThemePicker", "Select"]) };
        match action.as_deref() {
            Some("select:previous") => {
                sel = sel.saturating_sub(1);
                moved = true;
            }
            Some("select:next") => {
                sel = (sel + 1).min(count.saturating_sub(1));
                moved = true;
            }
            Some("select:first") => {
                sel = 0;
                moved = true;
            }
            Some("select:last") => {
                sel = count.saturating_sub(1);
                moved = true;
            }
            Some("theme:toggleSyntaxHighlighting") => toggle = true,
            Some("theme:editCustom") => edit = true,
            Some("select:accept") => commit = true,
            Some("select:cancel") => cancel = true,
            _ => {}
        }
        if moved {
            if let Some(picker) = self.theme_picker.as_mut() {
                picker.sel = sel;
            }
            self.preview_theme();
        }
        if toggle {
            let off = !syntax_off(&self.panel_user);
            match save_user_setting(&["syntaxHighlightingDisabled"], Some(json!(off))) {
                Ok(()) => {
                    if let Some(picker) = self.theme_picker.as_mut() {
                        picker.changed = true;
                    }
                }
                Err(error) => self.push_notice(format!("Could not save syntax highlighting: {error}")),
            }
            self.reload_panel_config();
        }
        if edit {
            // `theme:editCustom` works on a custom theme's row while themes
            // can be made.
            let picker = self.theme_picker.as_ref().unwrap();
            let id = picker.choices.get(picker.sel).map(|choice| choice.id.clone()).unwrap_or_default();
            let theme = theme_custom::slug_of(&id).and_then(theme_custom::find);
            if let Some(theme) = theme.filter(|_| !theme_custom::disabled()) {
                self.edit_custom_theme(Some(theme));
            }
            return true;
        }
        if commit {
            let id = {
                let picker = self.theme_picker.as_ref().unwrap();
                picker.choices.get(picker.sel).map(|choice| choice.id.clone()).unwrap_or_default()
            };
            if id == NEW_ROW {
                self.edit_custom_theme(None);
                return true;
            }
            let picker = self.theme_picker.take().unwrap();
            self.hint_at = Instant::now();
            match save_user_setting(&["theme"], Some(json!(id))) {
                Ok(()) => {
                    self.theme_name = id.clone();
                    self.theme = Theme::for_name(&id);
                    self.items.push(UiItem::CommandResult(picked_text(&id, &theme_custom::themes())));
                }
                Err(error) => {
                    self.theme = picker.saved;
                    self.theme_name = picker.saved_name;
                    self.items.push(UiItem::CommandResult(format!("Couldn't save Theme: {error}")));
                }
            }
            self.repin();
        }
        if cancel {
            let picker = self.theme_picker.take().unwrap();
            self.hint_at = Instant::now();
            self.theme = picker.saved;
            self.theme_name = picker.saved_name;
            if picker.changed || !self.fullscreen {
                const DISMISSED: &str = "Theme picker dismissed";
                super::memory_panel::record_local(self, "theme", DISMISSED);
                self.items.push(UiItem::CommandResult(DISMISSED.into()));
            } else {
                remove_transient_echo(&mut self.items, &picker.command);
            }
            self.repin();
        }
        true
    }

    fn edit_custom_theme(&mut self, theme: Option<CustomTheme>) {
        use serde_json::json;
        let Some(picker) = self.theme_picker.as_ref() else { return };
        let saved_name = picker.saved_name.clone();
        if let Some(setting) = theme.as_ref().map(CustomTheme::setting).filter(|setting| *setting != saved_name) {
            if let Err(error) = save_user_setting(&["theme"], Some(json!(setting))) {
                let picker = self.theme_picker.take().unwrap();
                self.hint_at = Instant::now();
                self.theme = picker.saved;
                self.theme_name = picker.saved_name;
                self.items.push(UiItem::CommandResult(format!("Couldn't save Theme: {error}")));
                self.repin();
                return;
            }
            self.theme_name = setting.clone();
            if let Some(picker) = self.theme_picker.as_mut() {
                picker.saved_name = setting;
                picker.changed = true;
            }
        }
        self.theme = Theme::for_name(&self.theme_name);
        let base = theme_custom::base_named(crate::system_theme::resolve(&self.theme_name)).unwrap_or("dark");
        let editor = Editor::new(theme.as_ref(), base);
        if let Some(picker) = self.theme_picker.as_mut() {
            picker.editor = Some(editor);
        }
        self.show_editor_preview();
        self.repin();
    }

    fn theme_editor_key(&mut self, key: KeyEvent) {
        let themes = theme_custom::themes();
        let height = self.last_height();
        let Some(editor) = self.theme_picker.as_mut().and_then(|picker| picker.editor.as_mut()) else { return };
        match editor.key(key, &themes, height) {
            Outcome::Stay => {}
            Outcome::Back => {
                let saved_name = self.theme_name.clone();
                let help = safe_mode_help(&saved_name, true);
                if let Some(picker) = self.theme_picker.as_mut() {
                    picker.editor = None;
                    picker.choices = choices(&theme_custom::themes(), !theme_custom::disabled());
                    let current = picker.choices.iter().position(|choice| choice.id == saved_name);
                    picker.sel = current.unwrap_or(0);
                    picker.current = current.unwrap_or(usize::MAX);
                    picker.saved_name = saved_name;
                    picker.help = help;
                }
                self.theme = Theme::for_name(&self.theme_name);
                self.repin();
                return;
            }
            Outcome::Named => {
                let theme = editor.theme();
                match theme_custom::save(&theme) {
                    Ok(()) => {
                        theme_custom::reload_user();
                        let setting = theme.setting();
                        match save_user_setting(&["theme"], Some(serde_json::json!(setting))) {
                            Ok(()) => {
                                self.theme_name = setting.clone();
                                if let Some(picker) = self.theme_picker.as_mut() {
                                    picker.saved_name = setting;
                                    picker.changed = true;
                                }
                            }
                            Err(error) => {
                                if let Some(editor) = self.theme_picker.as_mut().and_then(|picker| picker.editor.as_mut()) {
                                    editor.refused = Some((setting, error.to_string()));
                                }
                            }
                        }
                    }
                    Err(error) => crate::skills::debug_log_at("WARN", &format!("[theme] save {} failed: {error}", theme.slug)),
                }
            }
            Outcome::Saved => {
                let theme = editor.theme();
                match theme_custom::save(&theme) {
                    Ok(()) => theme_custom::reload_user(),
                    Err(error) => crate::skills::debug_log_at("WARN", &format!("[theme] save {} failed: {error}", theme.slug)),
                }
            }
            Outcome::Done => {
                self.finish_theme_editor();
                return;
            }
        }
        self.show_editor_preview();
    }

    fn finish_theme_editor(&mut self) {
        let Some(picker) = self.theme_picker.take() else { return };
        self.hint_at = Instant::now();
        let Some(editor) = picker.editor else { return };
        let theme = editor.theme();
        let setting = theme.setting();
        let name = theme.name;
        let not_in_use = format!("Saved custom theme \"{name}\", not in use");
        let text = match editor.refused {
            Some((refused, reason)) if refused == setting => format!("{not_in_use}: {reason}"),
            _ if setting == self.theme_name => format!("Using custom theme \"{name}\""),
            _ => match save_user_setting(&["theme"], Some(serde_json::json!(setting))) {
                Ok(()) => {
                    self.theme_name = setting;
                    format!("Using custom theme \"{name}\"")
                }
                Err(error) => format!("{not_in_use}: {error}"),
            },
        };
        self.theme = Theme::for_name(&self.theme_name);
        self.items.push(UiItem::CommandResult(text));
        self.repin();
    }

    fn show_editor_preview(&mut self) {
        let preview = self.theme_picker.as_ref().and_then(|picker| picker.editor.as_ref()).and_then(Editor::preview);
        self.theme = match preview {
            Some((base, overrides)) => Theme::custom(base, &overrides),
            None => Theme::for_name(&self.theme_name),
        };
    }

    fn last_height(&self) -> usize {
        crossterm::terminal::size().map_or(24, |(_, rows)| rows as usize)
    }

    pub(super) fn theme_editor_open(&self) -> bool {
        self.theme_picker.as_ref().is_some_and(|picker| picker.editor.is_some())
    }

    pub(super) fn theme_editor_paste(&mut self, text: &str) {
        if let Some(editor) = self.theme_picker.as_mut().and_then(|picker| picker.editor.as_mut()) {
            editor.paste(text);
        }
        self.show_editor_preview();
    }

    pub(super) fn preview_theme(&mut self) {
        if self.theme_picker.as_ref().is_some_and(|picker| picker.editor.is_none()) {
            self.theme = Theme::for_name(self.theme_setting());
        }
    }

    pub(super) fn theme_setting(&self) -> &str {
        let Some(picker) = self.theme_picker.as_ref().filter(|picker| picker.editor.is_none()) else {
            return &self.theme_name;
        };
        match picker.choices.get(picker.sel).filter(|choice| !choice.id.is_empty()) {
            Some(choice) => &choice.id,
            None => &picker.saved_name,
        }
    }

    pub(super) fn follow_custom_themes(&mut self) {
        theme_custom::watch();
        let generation = theme_custom::generation();
        if SEEN.swap(generation, Ordering::SeqCst) == generation {
            return;
        }
        super::frame_clock::changed();
        if let Some(picker) = self.theme_picker.as_mut().filter(|picker| picker.editor.is_none()) {
            let focused = picker.choices.get(picker.sel).map(|choice| choice.id.clone());
            picker.choices = choices(&theme_custom::themes(), !theme_custom::disabled());
            picker.sel = focused
                .and_then(|id| picker.choices.iter().position(|choice| choice.id == id))
                .unwrap_or(picker.sel.min(picker.choices.len().saturating_sub(1)));
            picker.current = picker.choices.iter().position(|choice| choice.id == picker.saved_name).unwrap_or(usize::MAX);
        }
        if self.theme_editor_open() {
            self.show_editor_preview();
        } else if theme_custom::slug_of(self.theme_setting()).is_some() {
            self.theme = Theme::for_name(self.theme_setting());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(slug: &str, name: &str) -> CustomTheme {
        CustomTheme { slug: slug.into(), name: name.into(), base: "light", overrides: Vec::new(), source: Source::User }
    }

    fn press(editor: &mut Editor, code: KeyCode, themes: &[CustomTheme]) -> Outcome {
        editor.key(KeyEvent::new(code, KeyModifiers::NONE), themes, 40)
    }

    fn typed(editor: &mut Editor, text: &str, themes: &[CustomTheme]) {
        for c in text.chars() {
            press(editor, KeyCode::Char(c), themes);
        }
    }

    fn text(lines: &[Line<'static>]) -> Vec<String> {
        lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>().trim_end().to_string()).collect()
    }

    #[test]
    fn the_picker_lists_presets_then_custom_themes_then_the_new_row() {
        let mut plugin = user("kit:sea", "Sea");
        plugin.source = Source::Plugin("kit".into());
        let rows = choices(&[user("mine", "Mine"), plugin], true);
        let shown: Vec<(&str, &str, Option<&str>)> =
            rows.iter().map(|row| (row.id.as_str(), row.label.as_str(), row.desc.as_deref())).collect();
        assert_eq!(shown.len(), 10);
        assert_eq!(shown[0], ("auto", "Auto (match terminal)", None));
        assert_eq!(shown[7], ("custom:mine", "Mine", Some("custom")));
        assert_eq!(shown[8], ("custom:kit:sea", "Sea", Some("from kit")));
        assert_eq!(shown[9], (NEW_ROW, "New custom theme\u{2026}", None));
        assert_eq!(choices(&[], false).len(), 7);
    }

    #[test]
    fn picked_themes_are_announced_by_name() {
        let themes = [user("mine", "My Theme")];
        assert_eq!(picked_text("custom:mine", &themes), "Using custom theme \"My Theme\"");
        assert_eq!(picked_text("custom:gone", &themes), "Using custom theme \"custom:gone\"");
        assert_eq!(picked_text("light", &themes), "Theme set to light");
    }

    #[test]
    fn a_new_theme_is_named_then_saved_under_a_free_slug() {
        let themes = [user("ocean", "Ocean")];
        let mut editor = Editor::new(None, "light");
        assert_eq!(editor.step(), Step::Name);
        assert_eq!(press(&mut editor, KeyCode::Enter, &themes), Outcome::Stay, "an empty name does nothing");
        let screen = text(&editor.lines(400, 40, &Theme::for_name("dark"), &themes));
        assert_eq!(screen[1], "  New custom theme");
        assert!(screen.iter().any(|row| row.ends_with("theme.json")), "{screen:?}");
        assert_eq!(screen.last().unwrap(), "  esc to cancel");
        typed(&mut editor, "  Ocean ", &themes);
        let screen = text(&editor.lines(400, 40, &Theme::for_name("dark"), &themes));
        assert!(screen.iter().any(|row| row.starts_with("  based on light \u{b7} saved to ") && row.ends_with("ocean-2.json")), "{screen:?}");
        assert_eq!(screen.last().unwrap(), "  enter to continue \u{b7} esc to cancel");
        assert_eq!(press(&mut editor, KeyCode::Enter, &themes), Outcome::Named);
        let theme = editor.theme();
        assert_eq!((theme.slug.as_str(), theme.name.as_str(), theme.base), ("ocean-2", "Ocean", "light"));
        assert_eq!(editor.step(), Step::Colors);
    }

    #[test]
    fn colours_are_edited_reset_and_previewed() {
        let mut editor = Editor::new(Some(&user("mine", "Mine")), "dark");
        assert_eq!(editor.step(), Step::Colors);
        typed(&mut editor, "claude", &[]);
        assert_eq!(
            editor.matches(),
            ["briefLabelClaude", "claude", "claudeBlueShimmer_FOR_SYSTEM_SPINNER", "claudeBlue_FOR_SYSTEM_SPINNER", "claudeShimmer"],
            "the filter matches any part of a token, case aside"
        );
        press(&mut editor, KeyCode::Down, &[]);
        press(&mut editor, KeyCode::Enter, &[]);
        assert_eq!(editor.value.string(), "rgb(215,119,87)", "the field starts at the token's colour");
        for _ in 0..15 {
            press(&mut editor, KeyCode::Backspace, &[]);
        }
        typed(&mut editor, "#12", &[]);
        assert_eq!(press(&mut editor, KeyCode::Enter, &[]), Outcome::Stay, "an unparsable colour is not saved");
        assert_eq!(editor.preview().unwrap().1, Vec::<(String, String)>::new());
        typed(&mut editor, "3", &[]);
        assert_eq!(editor.preview().unwrap().1, vec![("claude".to_string(), "#123".to_string())]);
        assert_eq!(press(&mut editor, KeyCode::Enter, &[]), Outcome::Saved);
        assert_eq!(editor.theme().overrides, vec![("claude".to_string(), "#123".to_string())]);
        let screen = text(&editor.lines(80, 40, &Theme::for_name("dark"), &[]));
        assert_eq!(screen[1], "  Mine \u{b7} based on light");
        assert_eq!(screen[2].trim_end(), "  \u{2315} claude");
        assert!(!screen.iter().any(|row| row.contains('\u{256d}') || row.contains('\u{2502}')), "{screen:?}");
        assert!(screen.contains(&"  \u{276f} \u{2588}\u{2588} claude (custom)".to_string()), "{screen:?}");
        assert!(screen.contains(&"  1 color customized \u{b7} mine.json".to_string()), "{screen:?}");
        assert!(screen.contains(&"  current: \u{2588}\u{2588} #123".to_string()));
        assert!(screen.contains(&"  preset: \u{2588}\u{2588} rgb(215,119,87)".to_string()));
        assert_eq!(screen.last().unwrap(), "  \u{2191}/\u{2193} to navigate \u{b7} tab to reset \u{b7} enter to edit \u{b7} esc to close");
        assert_eq!(press(&mut editor, KeyCode::Tab, &[]), Outcome::Saved);
        assert!(editor.theme().overrides.is_empty());
        assert_eq!(press(&mut editor, KeyCode::Tab, &[]), Outcome::Stay, "an uncustomized token has nothing to reset");
        typed(&mut editor, "zz", &[]);
        let screen = text(&editor.lines(80, 40, &Theme::for_name("dark"), &[]));
        assert!(screen.contains(&"  No colors match \"claudezz\"".to_string()), "{screen:?}");
        assert_eq!(press(&mut editor, KeyCode::Esc, &[]), Outcome::Done);
    }

    #[test]
    fn typing_the_preset_back_drops_the_override() {
        let mut theme = user("mine", "Mine");
        theme.overrides = vec![("text".into(), "#ffffff".into())];
        let mut editor = Editor::new(Some(&theme), "dark");
        typed(&mut editor, "text", &[]);
        let focused = editor.matches()[editor.focus];
        assert_eq!(focused, "inverseText");
        press(&mut editor, KeyCode::Down, &[]);
        assert_eq!(editor.matches()[editor.focus], "text");
        press(&mut editor, KeyCode::Enter, &[]);
        let screen = text(&editor.lines(80, 40, &Theme::for_name("dark"), &[]));
        assert_eq!(screen[1], "  Mine");
        assert!(screen.contains(&"  \u{2588}\u{2588} text".to_string()), "{screen:?}");
        assert!(screen.contains(&"  preset: rgb(0,0,0)".to_string()), "{screen:?}");
        assert_eq!(screen.last().unwrap(), "  enter to save \u{b7} esc to go back");
        press(&mut editor, KeyCode::Char('u'), &[]);
        editor.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL), &[], 40);
        typed(&mut editor, "rgb(0,0,0)", &[]);
        assert_eq!(press(&mut editor, KeyCode::Enter, &[]), Outcome::Saved);
        assert!(editor.theme().overrides.is_empty());
    }

    #[test]
    fn a_plugin_theme_is_forked_under_a_new_name() {
        let mut theme = user("kit:sea", "Sea");
        theme.source = Source::Plugin("kit".into());
        theme.overrides = vec![("claude".into(), "ansi:red".into())];
        let mut editor = Editor::new(Some(&theme), "dark");
        assert_eq!(editor.step(), Step::Name);
        let screen = text(&editor.lines(80, 40, &Theme::for_name("dark"), &[]));
        assert_eq!(screen[1], "  Fork Sea to your themes");
        assert!(screen.contains(&"  > Sea".to_string()), "{screen:?}");
        assert_eq!(press(&mut editor, KeyCode::Enter, &[]), Outcome::Named);
        let forked = editor.theme();
        assert_eq!((forked.slug.as_str(), forked.base), ("sea", "light"));
        assert_eq!(forked.overrides, theme.overrides);
        assert_eq!(forked.source, Source::User);
    }

    #[test]
    fn esc_at_the_name_goes_back_and_the_list_scrolls() {
        let mut editor = Editor::new(None, "dark");
        assert_eq!(press(&mut editor, KeyCode::Esc, &[]), Outcome::Back);
        let mut editor = Editor::new(Some(&user("mine", "Mine")), "dark");
        for _ in 0..10 {
            press(&mut editor, KeyCode::Down, &[]);
        }
        assert_eq!((editor.focus, editor.window), (10, 4));
        let screen = text(&editor.lines(80, 40, &Theme::for_name("dark"), &[]));
        assert!(screen.contains(&"    \u{2191} 4 more   \u{2193} 61 more".to_string()), "{screen:?}");
    }
}
