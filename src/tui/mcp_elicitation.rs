use std::cell::Cell;
use std::time::{Duration, Instant};

use bun_width::StringWidth;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::{Map, Value, json};

use super::markdown::Theme;
use super::misc_panels::{links::open_url, wrap};
use super::option_list::truncate;
use super::panel::{edit_text, paste_text};
use crate::terminal_io::screen_reader;

pub(super) enum Outcome {
    Reply(Value),
    Later,
}

const FRAME_PAD: usize = 2;
const PAD: &str = "  ";
const NH: usize = 6;
const AH: usize = 20;
const K9: usize = 3;
const SUN: usize = 12;
const Q2: usize = 60;
const JBT: usize = 24;

pub(super) struct Dialog {
    server: String,
    message: String,
    can_wait: bool,
    task_tag: String,
    phase: Phase,
    interrupts: super::dialog_guide::Presses,
}

enum Phase {
    Form(Form),
    Url(UrlPrompt),
}

fn task_tag(params: &Value) -> String {
    params.pointer("/_meta/io.modelcontextprotocol~1related-task/taskId").and_then(Value::as_str)
        .map(|id| format!(" (task {})", clean(&id.chars().take(8).collect::<String>())))
        .unwrap_or_default()
}

impl Dialog {
    pub(super) fn new(server: &str, params: &Value, can_wait: bool, legacy: bool) -> Option<Self> {
        let phase = match params.get("mode").and_then(Value::as_str) {
            Some("url") => Phase::Url(UrlPrompt::new(params.get("url")?.as_str()?, legacy, false)),
            None | Some("form") => Phase::Form(Form::new(params.get("requestedSchema")?)?),
            _ => return None,
        };
        Some(Self { server: clean(server), message: clean(params.get("message")?.as_str()?), can_wait, task_tag: task_tag(params), phase, interrupts: Default::default() })
    }

    pub(super) fn waiting(server: &str, params: &Value) -> Option<Self> {
        Some(Self {
            server: clean(server), message: clean(params.get("message")?.as_str()?), can_wait: false, task_tag: String::new(),
            phase: Phase::Url(UrlPrompt::new(params.get("url")?.as_str()?, true, true)),
            interrupts: Default::default(),
        })
    }

    pub(super) fn typing(&self) -> bool {
        matches!(&self.phase, Phase::Form(form) if form.text_focused())
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> Option<Outcome> {
        if let Some(cancel) = self.interrupts.press(&key, Instant::now()) {
            if cancel {
                return Some(respond("cancel"));
            }
            if super::panel::screen_reader_mode() && key.code == KeyCode::Char('c') {
                if let Phase::Form(form) = &mut self.phase {
                    if let Some(Field { input: FieldInput::Text { value, cursor, .. }, .. }) = form.fields.get_mut(form.focus) {
                        value.clear();
                        *cursor = 0;
                        form.error = None;
                    }
                }
            }
            return None;
        }
        if key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::SUPER) { return None; }
        match &mut self.phase {
            Phase::Form(form) => {
                let before = (form.focus, form.option);
                let result = form.key(key, self.can_wait);
                if result.is_none() && screen_reader::plain()
                    && (before != (form.focus, form.option)
                        || matches!(key.code, KeyCode::Char(' ' | 'y' | 'Y' | 'n' | 'N') | KeyCode::Delete | KeyCode::Backspace))
                {
                    if let Some(text) = form.announcement() {
                        screen_reader::announce(text, false);
                    }
                }
                result
            }
            Phase::Url(url) => url.key(key, self.can_wait),
        }
    }

    pub(super) fn paste(&mut self, text: &str) {
        if let Phase::Form(form) = &mut self.phase {
            if let Some(Field { input: FieldInput::Text { value, cursor, .. }, .. }) = form.fields.get_mut(form.focus) {
                let text: String = text.chars().filter(|ch| !ch.is_control()).collect();
                paste_text(value, cursor, &text);
            }
        }
    }

    pub(super) fn lines(&self, columns: usize, height: usize, fullscreen: bool, theme: &Theme) -> Vec<Line<'static>> {
        let width = columns.max(1);
        let inner = width.saturating_sub(2 * FRAME_PAD).max(1);
        let dim = theme.dim_style();
        let accent = Style::default().fg(theme.suggestion);
        let suffix = match &self.phase {
            Phase::Form(_) => "\u{201d} requests your input",
            Phase::Url(url) if url.waiting => "\u{201d} \u{2014} waiting for completion",
            Phase::Url(_) => "\u{201d} wants to open a URL",
        };
        let lead = "MCP server \u{201c}";
        let room = AH.max(width.saturating_sub(NH));
        let tagged = format!("{suffix}{}", self.task_tag);
        let tail = if room.saturating_sub(lead.width() + tagged.width()) >= SUN && room >= lead.width() + tagged.width() { tagged } else { suffix.to_string() };
        let title = if fullscreen {
            let name = truncate(&self.server, room.saturating_sub(lead.width() + tail.width()).max(1));
            truncate(&format!("{lead}{name}{tail}"), room)
        } else {
            format!("{lead}{}{suffix}{}", self.server, self.task_tag)
        };
        let reader = super::panel::screen_reader_mode();
        let pad = if reader { "" } else { PAD };
        let mut lines = Vec::new();
        if !reader {
            lines.push(Line::styled("\u{2500}".repeat(width), accent));
        }
        lines.push(Line::from(vec![Span::raw(pad), Span::styled(title, accent.add_modifier(Modifier::BOLD))]));
        let rows: Vec<String> = if self.message.is_empty() { Vec::new() } else { wrap(&self.message, room) };
        let rows: Vec<String> = rows.iter().map(|row| truncate(row, room)).collect();
        let keep = K9 + 1;
        if rows.len() <= keep {
            lines.extend(rows.into_iter().map(|row| Line::from(vec![Span::raw(pad), Span::styled(row, dim)])));
        } else {
            let shown = keep - 1;
            for row in &rows[..shown] {
                lines.push(Line::from(vec![Span::raw(pad), Span::styled(row.clone(), dim)]));
            }
            lines.push(Line::from(vec![Span::raw(pad), Span::styled(format!("\u{2026} (+{} more lines)", rows.len() - shown), dim)]));
        }
        if !reader { lines.push(Line::default()); }
        let room = height.saturating_sub(lines.len() + 3).max(1);
        let guide = match &self.phase {
            Phase::Form(form) => {
                form.lines(&mut lines, width, room, fullscreen, theme);
                form.guide(self.can_wait)
            }
            Phase::Url(url) => {
                url.lines(&mut lines, inner, room, theme);
                let escape = if self.can_wait { "answer later" } else { "cancel" };
                format!("Esc {escape} \u{b7} \u{2190}\u{2192} switch")
            }
        };
        if !reader { lines.push(Line::default()); }
        let guide = self.interrupts.pending().map_or(guide, |key| {
            if reader {
                format!("{} again to cancel", key.to_ascii_lowercase().replace('-', "+"))
            } else {
                format!("Press {key} again to cancel")
            }
        });
        for row in wrap(&guide, inner) {
            lines.push(Line::from(vec![Span::raw(pad), Span::styled(row, dim)]));
        }
        lines
    }
}

fn respond(action: &str) -> Outcome {
    Outcome::Reply(json!({"action": action}))
}

fn cancel(can_wait: bool) -> Outcome {
    if can_wait { Outcome::Later } else { respond("cancel") }
}

struct Form {
    fields: Vec<Field>,
    focus: usize,
    option: Option<usize>,
    error: Option<(usize, String)>,
    typed: String,
    typed_at: Option<Instant>,
}

impl Form {
    fn new(schema: &Value) -> Option<Self> {
        if schema.get("type")?.as_str()? != "object" { return None; }
        let required = schema.get("required").and_then(Value::as_array);
        let mut fields = Vec::new();
        for (key, schema) in schema.get("properties")?.as_object()? {
            fields.push(Field {
                key: key.clone(),
                label: clean(schema.get("title").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(key)),
                description: schema.get("description").and_then(Value::as_str).map(clean),
                required: required.is_some_and(|names| names.iter().any(|name| name.as_str() == Some(key))),
                input: FieldInput::new(schema)?,
            });
        }
        Some(Self { fields, focus: 0, option: None, error: None, typed: String::new(), typed_at: None })
    }

    fn announcement(&self) -> Option<String> {
        let Some(field) = self.fields.get(self.focus) else {
            let action = if self.focus == self.fields.len() { "Accept" } else { "Decline" };
            return Some(format!("{action} {}", screen_reader::SELECTED));
        };
        match &field.input {
            FieldInput::Text { .. } => None,
            FieldInput::Choice { choices, selected, .. } if self.option.is_some() => {
                let at = self.option?;
                Some(checked_label(&choices[at].1, selected.contains(&at)))
            }
            input => Some(format!("{}: {}", field.label, input.reader_value(true, false))),
        }
    }

    fn text_focused(&self) -> bool {
        matches!(self.fields.get(self.focus).map(|field| &field.input), Some(FieldInput::Text { .. }))
    }

    fn advance(&mut self, up: bool) {
        let count = self.fields.len() + 2;
        self.focus = (self.focus + if up { count - 1 } else { 1 }) % count;
        self.option = None;
        self.typed.clear();
    }

    fn submit(&mut self) -> Option<Outcome> {
        let mut content = Map::new();
        for (index, field) in self.fields.iter().enumerate() {
            match field.input.answer() {
                Ok(Some(answer)) => { content.insert(field.key.clone(), answer); }
                Ok(None) if !field.required => {}
                result => {
                    self.focus = index;
                    self.error = Some((index, result.err().unwrap_or_else(|| "This field is required".to_string())));
                    return None;
                }
            }
        }
        Some(Outcome::Reply(json!({"action":"accept", "content":content})))
    }

    fn key(&mut self, key: KeyEvent, can_wait: bool) -> Option<Outcome> {
        if key.code == KeyCode::Esc {
            if self.option.take().is_none() { return Some(cancel(can_wait)); }
            return None;
        }
        if !key.modifiers.contains(KeyModifiers::CONTROL) {
            if let Some(option) = self.option.as_mut() {
                let FieldInput::Choice { choices, selected, multi, .. } = &mut self.fields[self.focus].input else {
                    return None;
                };
                match key.code {
                    KeyCode::Up if *option == 0 && super::panel::screen_reader_mode() => self.option = None,
                    KeyCode::Down if *option + 1 == choices.len() && super::panel::screen_reader_mode() => self.advance(false),
                    KeyCode::Up => *option = (*option + choices.len() - 1) % choices.len(),
                    KeyCode::Down => *option = (*option + 1) % choices.len(),
                    KeyCode::Left => self.option = None,
                    KeyCode::Char(' ') | KeyCode::Enter => {
                        let advance = key.code == KeyCode::Enter;
                        if !*multi { selected.clear(); }
                        if let Some(index) = selected.iter().position(|at| at == option) { selected.remove(index); }
                        else { selected.push(*option); }
                        self.error = None;
                        if advance { self.advance(false); }
                        else if !*multi { self.option = None; }
                    }
                    KeyCode::Char(ch) => {
                        let typed = typeahead(&mut self.typed, &mut self.typed_at, ch);
                        if let Some(index) = choices.iter().position(|(_, label)| label.to_lowercase().starts_with(typed)) {
                            *option = index;
                        }
                    }
                    _ => {}
                }
                return None;
            }
            match key.code {
                KeyCode::Up | KeyCode::BackTab => { self.advance(true); return None; }
                KeyCode::Down | KeyCode::Tab => { self.advance(false); return None; }
                KeyCode::Enter => {
                    return match self.focus.cmp(&self.fields.len()) {
                        std::cmp::Ordering::Less => { self.advance(false); None }
                        std::cmp::Ordering::Equal => self.submit(),
                        std::cmp::Ordering::Greater => Some(respond("decline")),
                    };
                }
                KeyCode::Left | KeyCode::Right if self.focus >= self.fields.len() => {
                    self.focus = 2 * self.fields.len() + 1 - self.focus;
                    return None;
                }
                _ => {}
            }
        }
        let field = self.fields.get_mut(self.focus)?;
        match &mut field.input {
            FieldInput::Text { value, cursor, .. } => {
                if edit_text(value, cursor, key) { self.error = None; }
            }
            FieldInput::Bool(value) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                match key.code {
                    KeyCode::Char(' ') => *value = Some(!value.unwrap_or(false)),
                    KeyCode::Char('y' | 'Y') => *value = Some(true),
                    KeyCode::Char('n' | 'N') => *value = Some(false),
                    KeyCode::Backspace | KeyCode::Delete => *value = None,
                    _ => return None,
                }
                self.error = None;
            }
            FieldInput::Choice { choices, selected, multi, .. } if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                match key.code {
                    KeyCode::Right | KeyCode::Char(' ') => {
                        self.option = Some(if *multi && super::panel::screen_reader_mode() { 0 } else { selected.first().copied().unwrap_or(0) });
                    }
                    KeyCode::Backspace | KeyCode::Delete => { selected.clear(); self.error = None; }
                    KeyCode::Char(ch) => {
                        let typed = typeahead(&mut self.typed, &mut self.typed_at, ch);
                        self.option = choices.iter().position(|(_, label)| label.to_lowercase().starts_with(typed));
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        None
    }

    fn lines(&self, out: &mut Vec<Line<'static>>, columns: usize, room: usize, fullscreen: bool, theme: &Theme) {
        let dim = theme.dim_style();
        let reader = super::panel::screen_reader_mode();
        let budget = room.saturating_sub(4).max(1);
        let option_rows = if self.option.is_some() { (budget / 2).max(1) } else { 0 };
        let field_rows = budget.saturating_sub(option_rows).max(1);
        let start = self.focus.min(self.fields.len().saturating_sub(1)).saturating_sub(field_rows / 2)
            .min(self.fields.len().saturating_sub(field_rows));
        let widest = self.fields.iter().map(|field| field.label.width() + if field.required { 3 } else { 2 }).max().unwrap_or(0);
        let label_box = JBT.min(columns / 3).min(widest);
        let gutter = if columns < Q2 { 6 } else { 3 + label_box };
        let gutter_pad = format!("{PAD}{}", " ".repeat(gutter));
        let cut = |text: &str, room: usize| if fullscreen { truncate(text, room) } else { text.to_string() };
        for (index, field) in self.fields.iter().enumerate().skip(start).take(field_rows) {
            let focused = index == self.focus;
            let error = self.error.as_ref().filter(|(at, _)| *at == index).map(|(_, error)| error.as_str());
            let mark = Style::default().fg(if error.is_some() { theme.error } else { theme.suggestion });
            let label_style = if focused { mark.add_modifier(Modifier::BOLD) } else { Style::default() };
            let pointer = Span::styled(if focused { "\u{276f}" } else { " " }, mark);
            let colon = if field.required { "*:" } else { ":" };
            let expanded = focused && self.option.is_some();
            if reader {
                let value = field.input.reader_value(focused, expanded);
                out.push(Line::from(vec![pointer, Span::raw(format!(" {} {colon} {value}", field.label))]));
            } else {
                let stacked_rows = label_rows(field, columns);
                let short = truncate(&field.label, 8.max(columns.saturating_sub(NH + 7 + AH)));
                let stacked = stacked_rows.as_ref().is_some_and(|rows| rows.len() > 1 || columns < Q2);
                let taken = match (&stacked_rows, stacked) {
                    (None, _) => label_box.max(short.width() + 2),
                    (Some(_), true) => 4,
                    (Some(_), false) => gutter,
                };
                let value_room = AH.max(columns.saturating_sub(NH + 5 + taken));
                let value = field.input.spans(focused, expanded, value_room, fullscreen, if focused { label_style } else { Style::default() }, dim);
                match &stacked_rows {
                    None => {
                        let used = short.width() + colon.width();
                        let mut row = vec![Span::raw(PAD), pointer, Span::raw(" "), Span::styled(short, label_style), Span::styled(colon, dim)];
                        row.push(Span::raw(" ".repeat(label_box.saturating_sub(used) + 1)));
                        row.extend(value);
                        out.push(Line::from(row));
                    }
                    Some(rows) => {
                        let shift = if stacked { "  " } else { "" };
                        for (at, text) in rows.iter().enumerate() {
                            let lead = if at == 0 { pointer.clone() } else { Span::raw(" ") };
                            out.push(Line::from(vec![Span::raw(PAD), lead, Span::raw(format!(" {shift}")), Span::styled(text.clone(), label_style)]));
                        }
                        let indent = if stacked { format!("{PAD}      ") } else { gutter_pad.clone() };
                        out.push(Line::from([vec![Span::raw(indent)], value].concat()));
                    }
                }
            }
            if let (true, Some(cursor), FieldInput::Choice { choices, selected, multi, .. }) = (focused, self.option, &field.input) {
                let first = cursor.saturating_sub(option_rows / 2).min(choices.len().saturating_sub(option_rows));
                let label_room = AH.max(columns.saturating_sub(NH + gutter + 4));
                for (option, (_, label)) in choices.iter().enumerate().skip(first).take(option_rows) {
                    let chosen = selected.contains(&option);
                    let here = cursor == option;
                    if reader {
                        let pointer = if here { "\u{276f}" } else { " " };
                        out.push(Line::from(format!("{pointer} {}", checked_label(label, chosen))));
                        continue;
                    }
                    let glyph = match (*multi, chosen) { (true, true) => "\u{2612}", (true, false) => "\u{2610}", (false, true) => "\u{25c9}", (false, false) => "\u{25ef}" };
                    out.push(Line::from(vec![
                        Span::raw(gutter_pad.clone()),
                        Span::styled(if here { "\u{276f}" } else { " " }, Style::default().fg(theme.suggestion)),
                        Span::raw(" "),
                        Span::styled(glyph, if chosen { Style::default().fg(theme.success) } else { Style::default() }),
                        Span::raw(" "),
                        Span::styled(cut(&clean(label), label_room), if here { Style::default().fg(theme.suggestion).add_modifier(Modifier::BOLD) } else { Style::default() }),
                    ]));
                }
            }
            let note_room = AH.max(columns.saturating_sub(gutter + NH));
            if let Some(description) = field.description.as_deref() {
                let rows = if fullscreen { vec![truncate(description, note_room)] } else { wrap(description, note_room) };
                out.extend(rows.into_iter().map(|row| Line::from(vec![Span::raw(gutter_pad.clone()), Span::styled(row, dim)])));
            }
            if let Some(error) = error {
                out.push(Line::from(vec![Span::raw(gutter_pad.clone()), Span::styled(cut(error, note_room), Style::default().fg(theme.error).add_modifier(Modifier::ITALIC))]));
            }
        }
        if !reader && !self.fields.is_empty() {
            out.push(Line::default());
        }
        let focus = self.focus.checked_sub(self.fields.len());
        if reader {
            let selected = match focus {
                Some(0) => "Accept (selected)  Decline",
                Some(1) => " Accept   Decline (selected)",
                _ => " Accept    Decline",
            };
            out.push(Line::from(selected));
            return;
        }
        let mut row = vec![Span::raw(PAD)];
        for (at, label, color) in [(0, " Accept  ", theme.success), (1, " Decline", theme.error)] {
            let on = focus == Some(at);
            row.push(Span::styled(if on { "\u{276f}" } else { " " }, Style::default().fg(color)));
            row.push(Span::styled(label, if on { Style::default().fg(color).add_modifier(Modifier::BOLD) } else { Style::default().add_modifier(Modifier::DIM) }));
        }
        out.push(Line::from(row));
    }

    fn guide(&self, can_wait: bool) -> String {
        if super::panel::screen_reader_mode() {
            let mut parts = vec!["\u{2191}/\u{2193} to navigate", "backspace to unset"];
            let mut toggle = false;
            let mut select = false;
            let mut expand = false;
            for field in &self.fields {
                match &field.input {
                    FieldInput::Choice { multi, .. } => {
                        expand = true;
                        toggle |= *multi;
                        select |= !*multi;
                    }
                    FieldInput::Bool(_) => toggle = true,
                    FieldInput::Text { .. } => {}
                }
            }
            if expand {
                parts.push("\u{2192} to expand");
            }
            match (toggle, select) {
                (true, true) => parts.push("space to toggle or select"),
                (true, false) => parts.push("space to toggle"),
                (false, true) => parts.push("space to select"),
                _ => {}
            }
            parts.push(if can_wait { "esc to answer later" } else { "esc to cancel" });
            return parts.join(" \u{b7} ");
        }
        let mut parts = vec![if can_wait { "Esc to answer later" } else { "Esc to cancel" }, "\u{2191}/\u{2193} to navigate"];
        if let Some(field) = self.fields.get(self.focus) {
            parts.push("Backspace to unset");
            let open = self.option.is_some();
            match &field.input {
                FieldInput::Bool(_) => parts.push("Space to toggle"),
                FieldInput::Choice { multi: false, .. } => parts.push(if open { "Space to select" } else { "\u{2192} to expand" }),
                FieldInput::Choice { multi: true, .. } => parts.push(if open { "Space to toggle" } else { "\u{2192} to expand" }),
                FieldInput::Text { .. } => {}
            }
        }
        parts.join(" \u{b7} ")
    }
}

fn label_rows(field: &Field, columns: usize) -> Option<Vec<String>> {
    let text = format!("{}{}", field.label.split_whitespace().collect::<Vec<_>>().join(" "), if field.required { "*:" } else { ":" });
    let room = columns.saturating_sub(NH + 6 + AH);
    if columns >= Q2 && text.width() <= 8.max(room) {
        return None;
    }
    let width = 8.max(columns.saturating_sub(NH + 4));
    let rows = wrap(&text, width);
    const MAX_ROWS: usize = K9 + 1;
    if rows.len() <= MAX_ROWS {
        return Some(rows);
    }
    let mut kept = rows[..MAX_ROWS - 1].to_vec();
    kept.push(truncate(&rows[MAX_ROWS - 1..].join(" "), width));
    Some(kept)
}

struct Field {
    key: String,
    label: String,
    description: Option<String>,
    required: bool,
    input: FieldInput,
}

#[derive(Clone, Copy)]
enum TextKind { String, Integer, Number }

struct Constraint {
    kind: TextKind,
    format: Option<String>,
    min: Option<f64>,
    max: Option<f64>,
    min_len: Option<u64>,
    max_len: Option<u64>,
}

enum FieldInput {
    Text { value: String, cursor: usize, constraint: Constraint },
    Bool(Option<bool>),
    Choice { choices: Vec<(String, String)>, selected: Vec<usize>, multi: bool, min: Option<u64>, max: Option<u64> },
}

fn checked_label(label: &str, chosen: bool) -> String {
    let state = if chosen { "checked" } else { "not checked" };
    format!("{} ({state})", clean(label))
}

impl FieldInput {
    fn reader_value(&self, focused: bool, expanded: bool) -> String {
        match self {
            Self::Text { value, .. } if !focused && value.trim().is_empty() => "not set".to_string(),
            Self::Text { value, .. } => clean(value),
            Self::Bool(Some(answer)) => if *answer { "Yes" } else { "No" }.to_string(),
            Self::Bool(None) => "not set".to_string(),
            Self::Choice { .. } if expanded => "(expanded)".to_string(),
            Self::Choice { choices, selected, .. } => {
                let mut value = if focused { "(collapsed) ".to_string() } else { String::new() };
                if selected.is_empty() {
                    value.push_str("not set");
                }
                for (n, &at) in selected.iter().enumerate() {
                    if n > 0 { value.push_str(", "); }
                    value.push_str(&clean(&choices[at].1));
                }
                value
            }
        }
    }

    fn new(schema: &Value) -> Option<Self> {
        let kind = schema.get("type")?.as_str()?;
        let default = schema.get("default");
        match kind {
            "boolean" => Some(Self::Bool(default.and_then(Value::as_bool))),
            "string" | "array" if kind == "array" || schema.get("enum").is_some() || schema.get("oneOf").is_some() => {
                let multi = kind == "array";
                let choice_schema = if multi { schema.get("items")? } else { schema };
                let choices = choices(choice_schema, if multi { "anyOf" } else { "oneOf" })?;
                let index = |value: &Value| choices.iter().position(|(id, _)| value.as_str() == Some(id));
                let selected = if multi {
                    default.and_then(Value::as_array).map(|values| values.iter().filter_map(index).collect()).unwrap_or_default()
                } else {
                    default.and_then(index).into_iter().collect()
                };
                Some(Self::Choice { choices, selected, multi, min: schema.get("minItems").and_then(Value::as_u64), max: schema.get("maxItems").and_then(Value::as_u64) })
            }
            "string" | "integer" | "number" => {
                let kind = match kind { "integer" => TextKind::Integer, "number" => TextKind::Number, _ => TextKind::String };
                let value = match kind {
                    TextKind::String => default.and_then(Value::as_str).unwrap_or("").to_string(),
                    _ => default.and_then(Value::as_number).map(ToString::to_string).unwrap_or_default(),
                };
                let cursor = value.len();
                let constraint = Constraint {
                    kind, format: schema.get("format").and_then(Value::as_str).map(str::to_string),
                    min: schema.get("minimum").and_then(Value::as_f64), max: schema.get("maximum").and_then(Value::as_f64),
                    min_len: schema.get("minLength").and_then(Value::as_u64), max_len: schema.get("maxLength").and_then(Value::as_u64),
                };
                Some(Self::Text { value, cursor, constraint })
            }
            _ => None,
        }
    }

    fn answer(&self) -> Result<Option<Value>, String> {
        match self {
            Self::Bool(value) => Ok(value.map(Value::Bool)),
            Self::Text { value, constraint, .. } => constraint.answer(value),
            Self::Choice { choices, selected, multi, min, max } => {
                if selected.is_empty() { return Ok(None); }
                if !*multi { return Ok(Some(Value::String(choices[selected[0]].0.clone()))); }
                let count = selected.len() as u64;
                if let Some(min) = min.filter(|min| count < *min) { return Err(format!("Select at least {min} {}", plural(min, "item"))); }
                if let Some(max) = max.filter(|max| count > *max) { return Err(format!("Select at most {max} {}", plural(max, "item"))); }
                Ok(Some(Value::Array(selected.iter().map(|&index| Value::String(choices[index].0.clone())).collect())))
            }
        }
    }

    fn spans(&self, focused: bool, expanded: bool, room: usize, fullscreen: bool, style: Style, dim: Style) -> Vec<Span<'static>> {
        let cut = |text: String| if fullscreen { truncate(&text, room) } else { text };
        let unset = || Span::styled("not set", dim);
        match self {
            Self::Text { value, cursor, .. } if focused => {
                let width = room.min(60).max(1);
                let reversed = Style::default().add_modifier(Modifier::REVERSED);
                if value.is_empty() {
                    return vec![Span::styled("T", reversed), Span::styled("ype something\u{2026}", dim)];
                }
                let before = clean(&value[..*cursor]);
                let rest = clean(&value[*cursor..]);
                let mut chars = rest.chars();
                let under = chars.next().map_or_else(|| " ".to_string(), String::from);
                let after: String = chars.collect();
                let used = before.width();
                let start = if used >= width {
                    let mut cells = width.saturating_sub(1);
                    before.char_indices().rev().find_map(|(at, ch)| {
                        let w = bun_width::CharWidth::width(ch).unwrap_or(0);
                        if w > cells { return Some(at + ch.len_utf8()); }
                        cells -= w;
                        None
                    }).unwrap_or(0)
                } else { 0 };
                let before = before[start..].to_string();
                let left = width.saturating_sub(before.width() + under.width());
                vec![Span::raw(before), Span::styled(under, reversed), Span::raw(truncate(&after, left))]
            }
            Self::Text { value, .. } if !value.is_empty() => vec![Span::raw(cut(clean(value)))],
            Self::Bool(Some(answer)) => vec![Span::styled(if *answer { "Yes" } else { "No" }, style)],
            Self::Choice { .. } if expanded => vec![Span::styled("\u{25be}", dim)],
            Self::Choice { choices, selected, .. } => {
                let mut out = Vec::new();
                if focused {
                    out.push(Span::styled("\u{25b8} ", dim));
                }
                if selected.is_empty() {
                    out.push(unset());
                } else {
                    let value = selected.iter().map(|&index| choices[index].1.as_str()).collect::<Vec<_>>().join(", ");
                    out.push(Span::styled(cut(clean(&value)), style));
                }
                out
            }
            _ => vec![unset()],
        }
    }
}

impl Constraint {
    fn answer(&self, value: &str) -> Result<Option<Value>, String> {
        if value.is_empty() { return Ok(None); }
        match self.kind {
            TextKind::String => {
                let len = value.encode_utf16().count() as u64;
                let mut issues = Vec::new();
                if let Some(min) = self.min_len.filter(|min| len < *min) { issues.push(format!("Must be at least {min} {}", plural(min, "character"))); }
                if let Some(max) = self.max_len.filter(|max| len > *max) { issues.push(format!("Must be at most {max} {}", plural(max, "character"))); }
                match self.format.as_deref() {
                    Some("email") if !value.split_once('@').is_some_and(|(user, host)| !user.is_empty() && host.contains('.') && !value.chars().any(char::is_whitespace)) => issues.push("Must be a valid email address, e.g. user@example.com".into()),
                    Some("uri") if reqwest::Url::parse(value).is_err() => issues.push("Must be a valid URI, e.g. https://example.com".into()),
                    Some("date") if chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d").is_err() => issues.push("Must be a valid date, e.g. 2024-03-15, today, next Monday".into()),
                    Some("date-time") if chrono::DateTime::parse_from_rfc3339(value).is_err() => issues.push("Must be a valid date-time, e.g. 2024-03-15T14:30:00Z, tomorrow at 3pm".into()),
                    _ => {}
                }
                if !issues.is_empty() { return Err(issues.join("; ")); }
                Ok(Some(Value::String(value.to_string())))
            }
            _ => {
                let text = value.trim();
                if text.is_empty() { return Ok(None); }
                let integer = matches!(self.kind, TextKind::Integer);
                let kind = if integer { "an integer" } else { "a number" };
                let bound = |bound: f64| if bound.fract() == 0.0 && !integer { format!("{bound:.1}") } else { format!("{bound}") };
                let message = match (self.min, self.max) {
                    (Some(min), Some(max)) => format!("Must be {kind} between {} and {}", bound(min), bound(max)),
                    (Some(min), None) => format!("Must be {kind} >= {}", bound(min)),
                    (None, Some(max)) => format!("Must be {kind} <= {}", bound(max)),
                    (None, None) => format!("Must be {kind}"),
                };
                let Some(number) = text.parse::<f64>().ok().filter(|number| number.is_finite()) else { return Err(message) };
                let failed = [integer && number.fract() != 0.0, self.min.is_some_and(|min| number < min), self.max.is_some_and(|max| number > max)];
                let count = failed.iter().filter(|failed| **failed).count();
                if count > 0 { return Err(vec![message; count].join("; ")); }
                Ok(Some(serde_json::from_str::<Value>(text).ok().filter(Value::is_number).unwrap_or_else(|| json!(number))))
            }
        }
    }
}

fn plural(count: u64, word: &str) -> String {
    if count == 1 { word.to_string() } else { format!("{word}s") }
}

fn choices(schema: &Value, alternatives: &str) -> Option<Vec<(String, String)>> {
    let rows = if let Some(options) = schema.get(alternatives).and_then(Value::as_array) {
        options.iter().map(|option| {
            let id = option.get("const")?.as_str()?;
            Some((id.to_string(), option.get("title").and_then(Value::as_str).unwrap_or(id).to_string()))
        }).collect::<Option<Vec<_>>>()?
    } else {
        let names = schema.get("enumNames").and_then(Value::as_array);
        schema.get("enum")?.as_array()?.iter().enumerate().map(|(index, option)| {
            let id = option.as_str()?;
            let label = names.and_then(|items| items.get(index)).and_then(Value::as_str).unwrap_or(id);
            Some((id.to_string(), label.to_string()))
        }).collect::<Option<Vec<_>>>()?
    };
    (!rows.is_empty()).then_some(rows)
}

fn typeahead<'a>(typed: &'a mut String, at: &mut Option<Instant>, ch: char) -> &'a str {
    let now = Instant::now();
    if at.is_none_or(|at| now.duration_since(at) > Duration::from_secs(2)) { typed.clear(); }
    *at = Some(now);
    typed.extend(ch.to_lowercase());
    typed
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UrlAction { Open, Accept, Decline, Skip }

struct UrlPrompt {
    url: Result<String, String>,
    legacy: bool,
    waiting: bool,
    opened: bool,
    focus: usize,
    visible: Cell<bool>,
}

impl UrlPrompt {
    fn new(raw: &str, legacy: bool, waiting: bool) -> Self {
        let url = if !raw.chars().any(|ch| ch.is_whitespace() || !displayable(ch)) {
            reqwest::Url::parse(raw).ok().filter(|url| matches!(url.scheme(), "http" | "https") && url.host_str().is_some() && url.as_str().len() <= 8000)
                .map(|url| url.to_string())
        } else { None };
        Self { url: url.ok_or_else(|| clean(raw)), legacy, waiting, opened: waiting, focus: 0, visible: Cell::new(false) }
    }

    fn actions(&self) -> &'static [UrlAction] {
        use UrlAction::*;
        match (self.waiting, self.legacy, self.visible.get()) {
            (true, _, true) => &[Open, Skip],
            (true, _, false) => &[Skip],
            (false, _, false) => &[Decline],
            (false, true, true) => &[Accept, Decline],
            (false, false, true) => &[Open, Accept, Decline],
        }
    }

    fn key(&mut self, key: KeyEvent, can_wait: bool) -> Option<Outcome> {
        if !key.modifiers.is_empty() { return None; }
        let actions = self.actions();
        match key.code {
            KeyCode::Esc => return Some(cancel(can_wait)),
            KeyCode::Left => self.focus = (self.focus + actions.len() - 1) % actions.len(),
            KeyCode::Right | KeyCode::Tab => self.focus = (self.focus + 1) % actions.len(),
            KeyCode::Enter => match actions[self.focus.min(actions.len() - 1)] {
                UrlAction::Open => {
                    if let Ok(url) = &self.url {
                        self.opened = open_url(url);
                        if !self.legacy && self.opened { self.focus = 1; }
                    }
                }
                UrlAction::Accept => {
                    if self.legacy {
                        let Ok(url) = &self.url else { return None; };
                        open_url(url);
                    }
                    return Some(respond("accept"));
                }
                UrlAction::Decline => return Some(respond("decline")),
                UrlAction::Skip => return Some(respond("accept")),
            },
            _ => {}
        }
        None
    }

    fn lines(&self, out: &mut Vec<Line<'static>>, width: usize, room: usize, theme: &Theme) {
        let rows = wrap(self.url.as_ref().unwrap_or_else(|url| url), width.max(1));
        let budget = room.saturating_sub(6).max(1);
        let full = rows.len() <= budget && width >= 24 && room >= 6;
        self.visible.set(full && self.url.is_ok());
        for row in rows.iter().take(budget) {
            out.push(Line::raw(format!("{PAD}{row}")));
        }
        let note = if self.url.is_err() {
            Some(("This URL cannot be shown exactly as it would open, so opening it is disabled. Decline to continue.", theme.dim_style()))
        } else if !full {
            Some(("This URL extends past this screen \u{2014} its beginning is not visible here. Review it in full before you continue.", theme.dim_style()))
        } else if self.waiting {
            Some(("Waiting for the server to confirm completion\u{2026}", theme.dim_style().add_modifier(Modifier::ITALIC)))
        } else {
            None
        };
        if let Some((note, style)) = note {
            for row in wrap(note, width.max(1)) {
                out.push(Line::from(vec![Span::raw(PAD), Span::styled(row, style)]));
            }
        }
        let labels = self.actions().iter().map(|action| match action {
            UrlAction::Open if self.waiting => ("Reopen URL", theme.success),
            UrlAction::Open if self.opened => ("Open again", theme.success),
            UrlAction::Open => ("Open in browser", theme.success),
            UrlAction::Accept if self.legacy => ("Accept", theme.success),
            UrlAction::Accept => ("I'm done, continue", theme.success),
            UrlAction::Decline => ("Decline", theme.error),
            UrlAction::Skip => ("Skip confirmation", theme.success),
        }).collect::<Vec<_>>();
        out.push(Line::default());
        let start = out.len();
        buttons(out, &labels, Some(self.focus.min(labels.len() - 1)), width);
        for line in &mut out[start..] {
            line.spans.insert(0, Span::raw(" "));
        }
    }
}

fn buttons(out: &mut Vec<Line<'static>>, labels: &[(&str, ratatui::style::Color)], focus: Option<usize>, width: usize) {
    let mut spans = Vec::new();
    let mut remaining = width;
    for (index, &(label, color)) in labels.iter().enumerate() {
        let active = focus == Some(index);
        let label = truncate(&format!(" {} {label} ", if active { "❯" } else { " " }), width);
        let cells = label.width();
        if cells > remaining && !spans.is_empty() {
            out.push(Line::from(std::mem::take(&mut spans)));
            remaining = width;
        }
        remaining = remaining.saturating_sub(cells);
        spans.push(Span::styled(label, Style::default().fg(color).add_modifier(if active { Modifier::BOLD } else { Modifier::DIM })));
    }
    if !spans.is_empty() { out.push(Line::from(spans)); }
}

fn displayable(ch: char) -> bool {
    !ch.is_control() && !matches!(ch, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
}

fn clean(text: &str) -> String {
    text.chars().take(4096).map(|ch| if displayable(ch) { ch } else if ch.is_whitespace() { ' ' } else { '�' }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent { KeyEvent::new(code, KeyModifiers::NONE) }

    fn reply(outcome: Option<Outcome>) -> Value {
        match outcome { Some(Outcome::Reply(value)) => value, _ => panic!("expected a wire reply") }
    }

    #[test]
    fn elicitation_required_fields_keep_types_and_reject_empty_or_out_of_bounds_values() {
        let schema = json!({"message":"Please confirm","requestedSchema":{"type":"object","required":["name","flag","count"],"properties":{
            "name":{"type":"string","minLength":2},"flag":{"type":"boolean","default":false},"count":{"type":"integer","default":0,"minimum":1}
        }}});
        let mut dialog = Dialog::new("fixture", &schema, false, false).unwrap();
        for _ in 0..4 { assert!(dialog.key(key(KeyCode::Enter)).is_none()); }
        dialog.paste("Ada");
        for _ in 0..4 { assert!(dialog.key(key(KeyCode::Enter)).is_none()); }
        dialog.key(key(KeyCode::Backspace));
        dialog.paste("2");
        dialog.key(key(KeyCode::Enter));
        assert_eq!(reply(dialog.key(key(KeyCode::Enter))), json!({"action":"accept","content":{"name":"Ada","flag":false,"count":2}}));
    }

    #[test]
    fn elicitation_choices_return_server_ids_and_escape_distinguishes_task_from_inline() {
        let schema = json!({"message":"Choose","requestedSchema":{"type":"object","properties":{
            "color":{"type":"string","oneOf":[{"const":"red","title":"Warm"},{"const":"blue","title":"Cool"}]},
            "extras":{"type":"array","items":{"anyOf":[{"const":"tag0","title":"Tag"}]}}
        }}});
        let mut dialog = Dialog::new("fixture", &schema, true, false).unwrap();
        for code in [KeyCode::Right,KeyCode::Down,KeyCode::Enter,KeyCode::Right,KeyCode::Enter] { assert!(dialog.key(key(code)).is_none()); }
        assert_eq!(reply(dialog.key(key(KeyCode::Enter))), json!({"action":"accept","content":{"color":"blue","extras":["tag0"]}}));
        assert!(matches!(dialog.key(key(KeyCode::Esc)), Some(Outcome::Later)));
        let mut inline = Dialog::new("fixture", &schema, false, false).unwrap();
        assert_eq!(reply(inline.key(key(KeyCode::Esc))), json!({"action":"cancel"}));
    }

    #[test]
    fn elicitation_never_offers_opening_unsafe_or_unrendered_urls() {
        for url in ["file:///tmp/fixture", "https://example.invalid/\u{202e}confusing", "https://example.invalid/"] {
            let mut prompt = UrlPrompt::new(url, false, false);
            assert_eq!(reply(prompt.key(key(KeyCode::Enter), false)), json!({"action":"decline"}));
        }
    }

    fn rows(dialog: &Dialog, columns: usize) -> Vec<String> {
        dialog.lines(columns, 30, true, &Theme::for_name_with_color_level("dark", 3)).iter().map(|row| row.to_string().trim_end().to_string()).collect()
    }

    #[test]
    fn the_form_draws_the_reference_frame_and_guide() {
        let params = json!({"message":"Which one?","requestedSchema":{"type":"object","properties":{"pick":{"type":"string"}}}});
        let rule = "\u{2500}".repeat(100);
        let mut dialog = Dialog::new("fx", &params, false, false).unwrap();
        assert_eq!(rows(&dialog, 100), [
            rule.as_str(), "  MCP server \u{201c}fx\u{201d} requests your input", "  Which one?", "",
            "  \u{276f} pick:  Type something\u{2026}", "", "    Accept    Decline", "",
            "  Esc to cancel \u{b7} \u{2191}/\u{2193} to navigate \u{b7} Backspace to unset",
        ]);
        dialog.paste("blue");
        assert_eq!(rows(&dialog, 100)[4], "  \u{276f} pick:  blue");
        dialog.key(key(KeyCode::Enter));
        let focused_accept = rows(&dialog, 100);
        assert_eq!(focused_accept[4..], ["    pick:  blue", "", "  \u{276f} Accept    Decline", "", "  Esc to cancel \u{b7} \u{2191}/\u{2193} to navigate"]);
        let narrow = Dialog::new("fx", &params, false, false).unwrap();
        assert_eq!(rows(&narrow, 48)[4..], [
            "  \u{276f}   pick:", "        Type something\u{2026}", "", "    Accept    Decline", "",
            "  Esc to cancel \u{b7} \u{2191}/\u{2193} to navigate \u{b7} Backspace", "  to unset",
        ]);
        let task = Dialog::new("claude.ai Fixture", &params, true, false).unwrap();
        assert_eq!(rows(&task, 100).last().map(String::as_str), Some("  Esc to answer later \u{b7} \u{2191}/\u{2193} to navigate \u{b7} Backspace to unset"));
    }

    #[test]
    fn a_screen_reader_hears_which_options_are_selected() {
        let params = json!({"message":"Pick","requestedSchema":{"type":"object","properties":{
            "color":{"type":"string","enum":["red","blue"]},
            "tags":{"type":"array","items":{"anyOf":[{"const":"a","title":"Alpha"},{"const":"b","title":"Beta"}]},"default":["b"]}
        }}});
        let said = |dialog: &Dialog| {
            let lines = dialog.lines(100, 30, true, &Theme::for_name_with_color_level("dark", 3));
            let area = ratatui::layout::Rect::new(0, 0, 100, lines.len() as u16);
            let mut buffer = ratatui::buffer::Buffer::empty(area);
            ratatui::widgets::Widget::render(ratatui::widgets::Paragraph::new(lines), area, &mut buffer);
            screen_reader::window_rows(&buffer).into_iter().map(|row| row.trim().to_string()).collect::<Vec<_>>()
        };
        let mut dialog = Dialog::new("fx", &params, false, false).unwrap();
        crate::tui::panel::set_screen_reader(Some(true));
        for code in [KeyCode::Right, KeyCode::Down, KeyCode::Char(' '), KeyCode::Right] {
            dialog.key(key(code));
        }
        let single = said(&dialog);
        for code in [KeyCode::Esc, KeyCode::Down, KeyCode::Right] {
            dialog.key(key(code));
        }
        let multi = said(&dialog);
        dialog.key(key(KeyCode::Down));
        let moved = said(&dialog);
        dialog.key(key(KeyCode::Down));
        let accept = said(&dialog);
        crate::tui::panel::set_screen_reader(None);
        dialog.key(key(KeyCode::Up));
        dialog.key(key(KeyCode::Right));
        let drawn = rows(&dialog, 100);
        assert!(single.iter().any(|row| row == "red (not checked)"), "{single:?}");
        assert!(single.iter().any(|row| row == "\u{276f} blue (checked)"), "{single:?}");
        assert!(multi.iter().any(|row| row == "\u{276f} Alpha (not checked)"), "{multi:?}");
        assert!(multi.iter().any(|row| row == "Beta (checked)"), "{multi:?}");
        assert!(moved.iter().any(|row| row == "\u{276f} Beta (checked)"), "{moved:?}");
        assert!(accept.iter().any(|row| row == "Accept (selected)  Decline"), "{accept:?}");
        assert!(drawn.iter().any(|row| row.trim() == "\u{2610} Alpha"), "the glyphs stay drawn: {drawn:?}");
        assert!(drawn.iter().any(|row| row.trim() == "\u{276f} \u{2612} Beta"), "{drawn:?}");
    }

    #[test]
    fn double_interrupt_cancels_a_focused_server_field() {
        let params = json!({"message":"Name","requestedSchema":{"type":"object","properties":{"name":{"type":"string"}}}});
        for ch in ['c', 'd'] {
            let mut dialog = Dialog::new("fx", &params, true, false).unwrap();
            dialog.paste("Ada");
            let key = KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL);
            assert!(dialog.key(key).is_none());
            assert_eq!(reply(dialog.key(key)), json!({"action":"cancel"}));
        }
    }

    #[test]
    fn screen_reader_ctrl_c_clears_the_field_before_cancelling() {
        let params = json!({"message":"Name","requestedSchema":{"type":"object","properties":{
            "name":{"type":"string","default":"sample"}
        }}});
        let mut dialog = Dialog::new("fx", &params, false, false).unwrap();
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        crate::tui::panel::set_screen_reader(Some(true));
        assert!(dialog.key(ctrl_c).is_none());
        let cleared = rows(&dialog, 100);
        dialog.paste("Ada");
        dialog.key(key(KeyCode::Enter));
        let result = reply(dialog.key(key(KeyCode::Enter)));
        crate::tui::panel::set_screen_reader(None);
        assert!(cleared.iter().any(|row| row.trim() == "ctrl+c again to cancel"), "{cleared:?}");
        assert_eq!(result, json!({"action":"accept","content":{"name":"Ada"}}));
    }

    #[test]
    fn a_choice_field_names_its_expand_and_select_keys() {
        let params = json!({"message":"Pick","requestedSchema":{"type":"object","required":["color"],"properties":{"color":{"type":"string","enum":["red","blue"]}}}});
        let mut dialog = Dialog::new("fx", &params, false, false).unwrap();
        let closed = rows(&dialog, 100);
        assert_eq!(closed[4], "  \u{276f} color*:  \u{25b8} not set");
        assert!(closed.last().unwrap().ends_with("Backspace to unset \u{b7} \u{2192} to expand"), "{closed:?}");
        dialog.key(key(KeyCode::Right));
        let open = rows(&dialog, 100);
        assert_eq!(open[4..7], ["  \u{276f} color*:  \u{25be}".to_string(), format!("  {}\u{276f} \u{25ef} red", " ".repeat(11)), format!("  {}  \u{25ef} blue", " ".repeat(11))]);
        assert!(open.last().unwrap().ends_with("Space to select"), "{open:?}");
    }
}
