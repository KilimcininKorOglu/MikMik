use ratatui::text::{Line, Span};
use serde_json::{json, Value};

use crate::mods::ui;

use super::mod_render::{self, Context};
use super::App;

const PROMPT_HINT: &str = "prompt-hint";
const KEPT_UNITS: usize = 4096;

pub(super) fn one_line(text: &str) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut units = 0;
    joined
        .chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= KEPT_UNITS
        })
        .collect()
}

pub(super) fn hint_of(row: &str, mode: &str) -> String {
    let text = one_line(row);
    match text.find(mode).filter(|_| !mode.is_empty()) {
        None => text,
        Some(at) => {
            let rest = &text[at + mode.len()..];
            one_line(&format!("{}{}", &text[..at], rest.strip_prefix(" \u{b7} ").unwrap_or(rest)))
        }
    }
}

const COPY_HINT: &str = "ctrl+c to copy";

pub(super) fn without_copy_hint(row: &str) -> String {
    if let Some(rest) = row.strip_suffix(COPY_HINT) {
        if let Some(rest) = rest.strip_suffix(" \u{b7} ") {
            return rest.to_string();
        }
        if rest.trim().is_empty() {
            return rest.to_string();
        }
    }
    row.to_string()
}

fn holds_engine(tree: &Value) -> bool {
    match tree {
        Value::Object(node) => {
            node.get("type").and_then(Value::as_str) == Some("engine")
                || node.get("children").and_then(Value::as_array).is_some_and(|children| children.iter().any(holds_engine))
        }
        Value::Array(children) => children.iter().any(holds_engine),
        _ => false,
    }
}

#[derive(Debug, PartialEq)]
pub(super) enum Rewrite {
    Hint(String),
    Tree(Value, String),
}

pub(super) fn rewrite(tree: Option<&Value>, props: Option<&Value>, asked: &str) -> Option<Rewrite> {
    let tree = tree?;
    let engine_root = tree.get("type").and_then(Value::as_str) == Some("engine");
    let reached = props.and_then(|props| props.get("hint")).and_then(Value::as_str);
    let hint = reached.map_or_else(|| asked.to_string(), one_line);
    if !engine_root && !holds_engine(tree) {
        return Some(Rewrite::Tree(tree.clone(), hint));
    }
    let changed = reached.is_some_and(|reached| reached != asked);
    if !changed {
        return None;
    }
    Some(if engine_root { Rewrite::Hint(hint) } else { Rewrite::Tree(tree.clone(), hint) })
}

pub(super) fn rewritten_spans(rewrite: &Rewrite, columns: usize, lead: bool, theme: &super::markdown::Theme) -> Vec<Span<'static>> {
    let dim = theme.dim_style();
    let room = if lead { columns.saturating_sub(3) } else { columns };
    let mut spans = if lead { vec![Span::styled(" \u{b7} ", dim)] } else { Vec::new() };
    match rewrite {
        Rewrite::Hint(hint) => spans.push(Span::styled(super::option_list::truncate(hint, room), dim)),
        Rewrite::Tree(tree, hint) => {
            let hint = hint.clone();
            let engine = move |width: usize| vec![Line::from(Span::styled(super::option_list::truncate(&hint, width), dim))];
            let context = Context { theme, engine: &engine, focused: None, frame: 0, scroll: None, fields: None };
            let drawn = mod_render::draw(tree, room.max(1), &context);
            if let Some(line) = drawn.lines.into_iter().next() {
                spans.extend(super::option_list::truncate_spans(&line.spans, room));
            }
        }
    }
    spans
}

impl App {
    pub(super) fn mod_prompt_hint(&self, row: &str, mode: &str, columns: usize, lead: bool) -> Option<Vec<Span<'static>>> {
        if !crate::mods::declared() {
            return None;
        }
        let row = if self.fullscreen && self.status_right_slots()[0].is_some() { without_copy_hint(row) } else { row.to_string() };
        let hint = hint_of(&row, mode);
        let props = json!({ "isDraft": !self.input.text.is_empty(), "isWorking": self.streaming, "hint": hint });
        let drawn = ui::render(ui::render_input("PromptHint", PROMPT_HINT, None, props, None))?;
        let rewrite = rewrite(drawn.tree.as_ref(), drawn.props.as_ref(), &hint)?;
        Some(rewritten_spans(&rewrite, columns, lead, &self.theme))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hint_leaves_out_the_mode_and_its_separator() {
        assert_eq!(hint_of("accept edits on · ? for shortcuts", "accept edits on"), "? for shortcuts");
        assert_eq!(hint_of("-- INSERT -- manual mode on · esc to interrupt", "manual mode on"), "-- INSERT -- esc to interrupt");
        assert_eq!(hint_of("  Pasting\u{2026}\n  more ", "plan mode on"), "Pasting\u{2026} more");
        assert_eq!(hint_of("plan mode on", "plan mode on"), "");
    }

    #[test]
    fn a_right_hand_label_leaves_the_copy_hint_out_of_the_hint() {
        let row = "accept edits on · esc to interrupt · ctrl+c to copy";
        assert_eq!(hint_of(&without_copy_hint(row), "accept edits on"), "esc to interrupt");
        assert_eq!(hint_of(&without_copy_hint("plan mode on · ctrl+c to copy"), "plan mode on"), "");
        assert_eq!(without_copy_hint("ctrl+c to copy"), "");
        assert_eq!(without_copy_hint("plan mode on · ? for shortcuts"), "plan mode on · ? for shortcuts");
        assert_eq!(without_copy_hint("say ctrl+c to copy"), "say ctrl+c to copy");
    }

    #[test]
    fn only_a_rewritten_hint_replaces_the_row() {
        let engine = json!({ "type": "engine", "ref": "engine" });
        assert_eq!(rewrite(Some(&engine), Some(&json!({ "hint": "? for shortcuts" })), "? for shortcuts"), None);
        assert_eq!(rewrite(None, None, "? for shortcuts"), None);
        assert_eq!(
            rewrite(Some(&engine), Some(&json!({ "hint": "  ship   it " })), "? for shortcuts"),
            Some(Rewrite::Hint("ship it".into()))
        );
        let own = json!({ "type": "Text", "props": {}, "children": ["mine"] });
        assert_eq!(rewrite(Some(&own), None, "? for shortcuts"), Some(Rewrite::Tree(own.clone(), "? for shortcuts".into())));
        let wrapped = json!({ "type": "Box", "props": {}, "children": [{ "type": "Text", "props": {}, "children": ["x"] }, engine] });
        assert_eq!(rewrite(Some(&wrapped), Some(&json!({ "hint": "a" })), "a"), None);
    }

    #[test]
    fn the_rewritten_row_draws_a_dim_separator_then_the_drawing_cut_to_the_room() {
        let theme = super::super::markdown::Theme::for_name("dark");
        let text = |spans: &[Span<'static>]| spans.iter().map(|span| span.content.as_ref()).collect::<String>();
        let spans = rewritten_spans(&Rewrite::Hint("deploys pending: 3".into()), 40, true, &theme);
        assert_eq!(text(&spans), " \u{b7} deploys pending: 3");
        assert!(spans.iter().all(|span| span.style == theme.dim_style()));
        let spans = rewritten_spans(&Rewrite::Hint("deploys pending: 3".into()), 10, true, &theme);
        assert_eq!(text(&spans), " \u{b7} deploy\u{2026}");
        let own = json!({ "type": "Text", "props": { "color": "warning" }, "children": ["mine"] });
        let spans = rewritten_spans(&Rewrite::Tree(own, "x".into()), 40, true, &theme);
        assert_eq!(text(&spans), " \u{b7} mine");
        let spans = rewritten_spans(&Rewrite::Hint("ship".into()), 40, false, &theme);
        assert_eq!(text(&spans), "ship");
    }
}
