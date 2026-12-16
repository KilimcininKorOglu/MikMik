use std::collections::BTreeMap;

use bun_width::StringWidth;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::{Map, Value};

use super::{Outcome, Plugin, View};
use crate::tui::hints::{dialog_row, Declaration, Hint};
use crate::tui::markdown::Theme;

const SAVED: &str = "Saved plugin options";
const KEPT: &str = "Kept plugin options";

struct Field {
    key: String,
    label: String,
    hint: Option<String>,
    kind: Kind,
}

enum Kind {
    Select(Vec<String>),
    Text {
        required: bool,
        mask: bool,
        placeholder: Option<&'static str>,
        number: Option<Value>,
    },
}

pub(super) enum Target {
    Plugin,
    Other { saved: Map<String, Value>, save: Box<dyn Fn(&Map<String, Value>) -> Result<(), String>> },
}

pub(super) struct Form {
    title: String,
    subtitle: String,
    schema: Map<String, Value>,
    fields: Vec<Field>,
    values: BTreeMap<String, String>,
    focus: usize,
    cursor: usize,
    target: Target,
}

enum Step {
    Stay,
    Cancel,
    Submit,
}

fn first_line(text: &str) -> &str {
    text.split(['\r', '\n']).next().unwrap_or("").trim()
}

impl Form {
    fn new(title: String, subtitle: String, schema: Map<String, Value>, saved: &Map<String, Value>, target: Target) -> Form {
        let inputs = crate::plugin_market::configure_inputs(&schema, saved);
        let values: BTreeMap<String, String> =
            inputs.iter().map(|(key, value)| (key.clone(), value.as_str().unwrap_or("").to_string())).collect();
        let fields: Vec<Field> = schema
            .iter()
            .map(|(key, option)| {
                let label = option.get("title").and_then(Value::as_str).filter(|title| !title.is_empty()).unwrap_or(key).to_string();
                let hint = option.get("description").and_then(Value::as_str).filter(|text| !text.is_empty()).map(str::to_string);
                let kind = match crate::plugin_market::configure_choices_for(option) {
                    Some(choices) => Kind::Select(choices),
                    None => {
                        let mask = option.get("sensitive").and_then(Value::as_bool) == Some(true);
                        let kept = mask && saved.contains_key(key);
                        Kind::Text {
                            required: option.get("required").and_then(Value::as_bool) == Some(true) && !kept,
                            mask,
                            placeholder: kept.then_some("(unchanged)"),
                            number: (option.get("type").and_then(Value::as_str) == Some("number")).then(|| option.clone()),
                        }
                    }
                };
                Field { key: key.clone(), label, hint, kind }
            })
            .collect();
        let cursor = match fields.first() {
            Some(field @ Field { kind: Kind::Text { .. }, .. }) => values.get(&field.key).map_or(0, String::len),
            _ => 0,
        };
        Form { title, subtitle, schema, fields, values, focus: 0, cursor, target }
    }

    fn value(&self, field: &Field) -> &str {
        self.values.get(&field.key).map_or("", String::as_str)
    }

    fn invalid(&self, field: &Field) -> Option<String> {
        let Kind::Text { number: Some(option), .. } = &field.kind else { return None };
        let line = first_line(self.value(field));
        (!line.is_empty() && crate::plugin_market::number_input(line, option).is_none()).then(|| crate::plugin_market::number_hint(option))
    }

    fn problem(&self, field: &Field) -> Option<String> {
        let Kind::Text { required, .. } = &field.kind else { return None };
        if *required && self.value(field).trim().is_empty() {
            return Some(format!("{} is required", field.label));
        }
        self.invalid(field)
    }

    fn blocking(&self) -> Option<String> {
        self.fields.iter().find_map(|field| self.problem(field))
    }

    fn focus_on(&mut self, to: isize) {
        let to = to.clamp(0, self.fields.len() as isize) as usize;
        if to == self.focus {
            return;
        }
        self.focus = to;
        if let Some(field @ Field { kind: Kind::Text { .. }, .. }) = self.fields.get(to) {
            self.cursor = self.value(field).len();
        }
    }

    fn submit(&self) -> Step {
        if self.blocking().is_some() {
            Step::Stay
        } else {
            Step::Submit
        }
    }

    fn key(&mut self, key: KeyEvent) -> Step {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let focus = self.focus as isize;
        match key.code {
            KeyCode::Esc => return Step::Cancel,
            KeyCode::Up => self.focus_on(focus - 1),
            KeyCode::Char('p') if ctrl => self.focus_on(focus - 1),
            KeyCode::Down => self.focus_on(focus + 1),
            KeyCode::Char('n') if ctrl => self.focus_on(focus + 1),
            KeyCode::Tab | KeyCode::BackTab => {}
            KeyCode::Enter => match self.fields.get(self.focus).map(|field| &field.kind) {
                Some(Kind::Text { .. }) if self.focus + 1 == self.fields.len() => return self.submit(),
                Some(_) => self.focus_on(focus + 1),
                None => return self.submit(),
            },
            KeyCode::Left | KeyCode::Right if matches!(self.fields.get(self.focus), Some(Field { kind: Kind::Select(_), .. })) => {
                let Some(Field { key: name, kind: Kind::Select(choices), .. }) = self.fields.get(self.focus) else { return Step::Stay };
                if choices.is_empty() {
                    return Step::Stay;
                }
                let current = self.values.get(name).and_then(|value| choices.iter().position(|choice| choice == value));
                let step = if key.code == KeyCode::Left { choices.len() - 1 } else { 1 };
                let next = current.map_or(if key.code == KeyCode::Left { choices.len() - 1 } else { 0 }, |at| (at + step) % choices.len());
                let (name, choice) = (name.clone(), choices[next].clone());
                self.values.insert(name, choice);
            }
            _ => {
                if let Some(Field { key: name, kind: Kind::Text { .. }, .. }) = self.fields.get(self.focus) {
                    let name = name.clone();
                    let value = self.values.entry(name).or_default();
                    crate::tui::panel::edit_text(value, &mut self.cursor, key);
                }
            }
        }
        Step::Stay
    }

    fn input_spans(&self, value: &str, mask: bool, placeholder: Option<&str>) -> Vec<Span<'static>> {
        let cursor_style = Style::default().add_modifier(Modifier::REVERSED);
        if value.is_empty() {
            let mut chars = placeholder.unwrap_or("").chars();
            return match chars.next() {
                Some(first) => vec![
                    Span::styled(first.to_string(), cursor_style),
                    Span::styled(chars.collect::<String>(), Style::default().add_modifier(Modifier::DIM)),
                ],
                None => vec![Span::styled(" ", cursor_style)],
            };
        }
        let shown = |text: &str| if mask { "*".repeat(text.chars().count()) } else { text.to_string() };
        let cursor = self.cursor.min(value.len());
        let mut spans = vec![Span::raw(shown(&value[..cursor]))];
        match value[cursor..].chars().next() {
            Some(under) => {
                spans.push(Span::styled(shown(&under.to_string()), cursor_style));
                spans.push(Span::raw(shown(&value[cursor + under.len_utf8()..])));
            }
            None => spans.push(Span::styled(" ", cursor_style)),
        }
        spans
    }

    fn lines(&self, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let inner = width.saturating_sub(4).max(1);
        let accent = Style::default().fg(theme.suggestion);
        let dim = theme.dim_style();
        let error = Style::default().fg(theme.error);
        let mut out = vec![
            Line::from("\u{2500}".repeat(width)),
            Line::from(vec![Span::raw("  "), Span::styled(self.title.clone(), Style::default().add_modifier(Modifier::BOLD))]),
            Line::from(vec![Span::raw("  "), Span::styled(self.subtitle.clone(), dim)]),
            Line::default(),
        ];
        let label_width = self.fields.iter().map(|field| field.label.width()).max().unwrap_or(0);
        for (index, field) in self.fields.iter().enumerate() {
            let focused = index == self.focus;
            let value = self.value(field);
            let label_style = if focused { Style::default() } else { dim };
            let missing = matches!(field.kind, Kind::Text { required: true, .. }) && value.trim().is_empty();
            let mut spans = vec![
                Span::raw("  "),
                Span::styled(if focused { "\u{276f} " } else { "  " }, if focused { accent } else { Style::default() }),
                Span::styled(field.label.clone(), label_style),
                if missing { Span::styled("*", error.patch(label_style)) } else { Span::styled(" ", label_style) },
                Span::styled(format!("{} ", " ".repeat(label_width.saturating_sub(field.label.width()))), label_style),
            ];
            let room = inner.saturating_sub(label_width + 5).max(1);
            match &field.kind {
                Kind::Select(choices) => {
                    let shown = choices.iter().find(|choice| *choice == value).or(choices.first()).map_or(value, String::as_str).to_string();
                    if focused {
                        spans.push(Span::styled("\u{25c0} ", dim));
                        spans.push(Span::raw(shown));
                        spans.push(Span::styled(" \u{25b6}", dim));
                    } else {
                        spans.push(Span::raw(shown));
                    }
                }
                Kind::Text { mask, placeholder, .. } if focused => spans.extend(self.input_spans(value, *mask, *placeholder)),
                Kind::Text { mask, .. } if !value.is_empty() => {
                    spans.push(Span::raw(if *mask { "*".repeat(value.width().min(room)) } else { value.to_string() }));
                }
                Kind::Text { placeholder, .. } => spans.push(Span::styled(placeholder.unwrap_or("").to_string(), dim)),
            }
            out.push(Line::from(spans));
        }
        // The Save row: bold while focused, dim while a row holds it back,
        // that problem beside it while focused.
        let on_save = self.focus == self.fields.len();
        let blocking = self.blocking();
        out.push(Line::default());
        let mut save = Style::default();
        if on_save {
            save = save.add_modifier(Modifier::BOLD);
        }
        if blocking.is_some() {
            save = save.add_modifier(Modifier::DIM);
        }
        let mut spans = vec![
            Span::raw("  "),
            Span::styled(if on_save { "\u{276f} " } else { "  " }, if on_save { accent } else { Style::default() }),
            Span::styled("Save", save),
        ];
        if let Some(problem) = blocking.filter(|_| on_save) {
            spans.push(Span::styled(format!(" \u{b7} {problem}"), error));
        }
        out.push(Line::from(spans));
        out.push(Line::default());
        let focused = self.fields.get(self.focus);
        match (focused.and_then(|field| self.invalid(field)), focused.and_then(|field| field.hint.as_deref())) {
            (Some(problem), _) => out.push(Line::from(vec![Span::raw("  "), Span::styled(format!("\u{2718} {problem}"), error)])),
            (None, Some(hint)) => {
                for row in super::super::wrap(hint, inner) {
                    out.push(Line::from(vec![Span::raw("  "), Span::styled(row, dim)]));
                }
            }
            (None, None) => out.push(Line::default()),
        }
        out.push(Line::default());
        let select = matches!(focused, Some(Field { kind: Kind::Select(_), .. }));
        let keys = Declaration {
            hints: vec![
                Hint::action("select:previous", "Select", Some("move")),
                Hint::action("select:next", "Select", Some("move")),
                Hint::action("select:accept", "Select", Some("continue")),
                Hint::action("select:cancel", "Select", None),
                Hint::on("left", ""),
                Hint { on: vec!["left".into(), "right".into()], hint: Some(if select { "change" } else { "" }.into()), ..Hint::default() },
                Hint::action("confirm:nextField", "Select", None),
                Hint::action("confirm:cycleMode", "Select", None),
            ],
            node: true,
            inside: true,
            ..Declaration::default()
        };
        let guide = dialog_row(&[keys], Vec::new(), Some("continue"), Some(""), Some(inner));
        out.push(Line::from(vec![Span::raw("  "), Span::styled(guide, dim)]));
        out
    }
}

impl Plugin {
    pub(super) fn open_options(&mut self, index: usize) {
        let Some(plugin) = self.installed.get(index) else { return };
        let saved = crate::plugin_market::saved_options(&plugin.id);
        let title = format!("Configure {}", crate::plugin_market::panel_display_name(plugin));
        let form = Form::new(title, "Plugin options".into(), plugin.options.clone(), &saved, Target::Plugin);
        self.view = View::Options(index, Box::new(form));
    }

    pub(super) fn open_form(
        &mut self,
        index: usize,
        title: String,
        subtitle: String,
        schema: Map<String, Value>,
        saved: Map<String, Value>,
        save: Box<dyn Fn(&Map<String, Value>) -> Result<(), String>>,
    ) {
        let mut form = Form::new(title, subtitle, schema, &saved, Target::Plugin);
        form.target = Target::Other { saved, save };
        self.view = View::Options(index, Box::new(form));
    }

    pub(super) fn offers_options(&self, index: usize) -> bool {
        self.installed
            .get(index)
            .is_some_and(|plugin| !plugin.options.is_empty() && crate::plugin_market::panel_configure_refusal(&plugin.id).is_none())
    }

    pub(super) fn options_key(&mut self, key: KeyEvent) -> Outcome {
        let View::Options(index, form) = &mut self.view else { return Outcome::Stay };
        let index = *index;
        let outcome = match (form.key(key), &form.target) {
            (Step::Stay, _) => return Outcome::Stay,
            (Step::Cancel, Target::Plugin) => return self.close(Some(KEPT.into())),
            (Step::Cancel, Target::Other { .. }) => {
                self.error = None;
                self.view = View::Installed(index, 0);
                return Outcome::Stay;
            }
            (Step::Submit, Target::Plugin) => {
                let Some(id) = self.installed.get(index).map(|plugin| plugin.id.clone()) else { return Outcome::Stay };
                crate::plugin_market::panel_save_options(&id, &form.schema, &form.values).map(|written| !written.is_empty())
            }
            (Step::Submit, Target::Other { saved, save }) => save(&crate::plugin_market::form_values(&form.schema, &form.values, saved)).map(|()| true),
        };
        match outcome {
            Ok(changed) => {
                self.mark_changed(changed);
                self.close(Some(if changed { SAVED } else { KEPT }.into()))
            }
            Err(message) => {
                self.error = Some(format!("Couldn't save options: {message}"));
                self.view = View::Installed(index, 0);
                Outcome::Stay
            }
        }
    }

    pub(super) fn options_lines(form: &Form, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        form.lines(width, theme)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn press(form: &mut Form, code: KeyCode) -> &'static str {
        match form.key(KeyEvent::new(code, KeyModifiers::NONE)) {
            Step::Stay => "stay",
            Step::Cancel => "cancel",
            Step::Submit => "submit",
        }
    }

    fn rows(form: &Form) -> Vec<String> {
        let theme = Theme::default();
        form.lines(60, &theme).iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>().trim_end().to_string()).collect()
    }

    #[test]
    fn the_form_reads_its_rows_and_holds_save_back_until_they_pass() {
        let schema = json!({
            "mode": {"type": "string", "title": "Mode", "options": ["fast", "safe"], "default": "safe", "description": "How it runs"},
            "token": {"type": "string", "title": "Token", "sensitive": true, "required": true},
            "host": {"type": "string", "title": "Host", "required": true},
            "port": {"type": "number", "title": "Port", "min": 1, "max": 9}
        });
        let saved = json!({"mode": "fast", "token": "s3cret"});
        let mut form = Form::new("Configure Demo".into(), "Plugin options".into(), schema.as_object().unwrap().clone(), saved.as_object().unwrap(), Target::Plugin);
        let shown = rows(&form);
        assert_eq!(&shown[1..4], ["  Configure Demo", "  Plugin options", ""]);
        assert_eq!(shown[4], "  \u{276f} Mode   \u{25c0} fast \u{25b6}");
        assert_eq!(shown[5], "    Token  (unchanged)");
        assert_eq!(shown[6], "    Host*");
        assert_eq!(shown[7], "    Port");
        assert_eq!(shown[11], "  How it runs");
        press(&mut form, KeyCode::Right);
        assert_eq!(form.values["mode"], "safe");
        for _ in 0..4 {
            press(&mut form, KeyCode::Down);
        }
        assert_eq!(press(&mut form, KeyCode::Enter), "stay");
        assert_eq!(rows(&form)[9], "  \u{276f} Save \u{b7} Host is required");
        press(&mut form, KeyCode::Up);
        press(&mut form, KeyCode::Up);
        for ch in "example.com".chars() {
            press(&mut form, KeyCode::Char(ch));
        }
        press(&mut form, KeyCode::Down);
        press(&mut form, KeyCode::Char('4'));
        press(&mut form, KeyCode::Char('2'));
        assert_eq!(rows(&form)[11], "  \u{2718} It takes a number between 1 and 9.");
        press(&mut form, KeyCode::Backspace);
        assert_eq!(press(&mut form, KeyCode::Enter), "submit");
        assert_eq!(form.values["host"], "example.com");
        assert_eq!(form.values["port"], "4");
        assert_eq!(press(&mut form, KeyCode::Esc), "cancel");
    }
}
