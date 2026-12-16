use ratatui::text::Line;
use serde_json::{json, Value};

use crate::mods::rows::{self, ShownRow};
use crate::mods::ui;

use super::markdown::Theme;
use super::mod_render::{self, Context};
use super::{App, UiItem};

const PROTOTYPE_KEYS: [&str; 12] = [
    "__proto__", "__defineGetter__", "__defineSetter__", "__lookupGetter__", "__lookupSetter__", "constructor",
    "hasOwnProperty", "isPrototypeOf", "propertyIsEnumerable", "toLocaleString", "toString", "valueOf",
];

#[derive(Clone, Debug, PartialEq)]
pub(super) struct ModRow {
    pub plugin: String,
    pub component: String,
    pub request_id: String,
    pub text: String,
    pub data: Option<Value>,
}

impl ModRow {
    fn props(&self) -> Value {
        let mut props = json!({ "text": self.text });
        if let Some(data) = &self.data {
            props["data"] = data.clone();
        }
        props
    }
}

fn is_uuid(text: &str) -> bool {
    let parts: Vec<&str> = text.split('-').collect();
    parts.len() == 5
        && parts.iter().zip([8, 4, 4, 4, 12]).all(|(part, len)| part.len() == len && part.chars().all(|c| c.is_ascii_hexdigit()))
}

fn clean(text: &str) -> String {
    crate::policy_helpers::strip_ansi(text)
        .chars()
        .filter(|c| matches!(c, '\t' | '\n') || !(c.is_control() || crate::agent_hooks::is_format_char(*c) || matches!(c, '\u{2028}' | '\u{2029}')))
        .collect()
}

pub(super) fn site_of(row: &ShownRow) -> Option<ModRow> {
    let plugin = row.plugin_row.get("plugin")?.as_str()?;
    let name = row.plugin_row.get("name")?.as_str()?;
    if rows::name_plugin(name) != Some(plugin) || !is_uuid(&row.uuid) || plugin == "*" || PROTOTYPE_KEYS.contains(&plugin) {
        return None;
    }
    let text = clean(&row.text);
    if text.trim().is_empty() {
        return None;
    }
    Some(ModRow {
        plugin: plugin.to_string(),
        component: name[plugin.len() + 1..].to_string(),
        request_id: format!("row:{}", row.uuid),
        text,
        data: row.plugin_row.get("data").cloned(),
    })
}

fn js_string(value: Option<&Value>) -> String {
    match value {
        None => "undefined".into(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(items)) => items.iter().map(|item| if item.is_null() { String::new() } else { js_string(Some(item)) }).collect::<Vec<_>>().join(","),
        Some(Value::Object(_)) => "[object Object]".into(),
        Some(other) => other.to_string(),
    }
}

pub(super) fn engine_lines(text: &str, width: usize, detailed: bool, theme: &Theme) -> Vec<Line<'static>> {
    let text = clean(text);
    let text = text.trim();
    let (shown, wrap, width) = if detailed {
        (text.to_string(), "wrap", width.saturating_sub(10))
    } else {
        let first = text.split('\n').next().unwrap_or_default();
        let shown = if first == text { first.to_string() } else { format!("{}\u{2026}", first.trim_end()) };
        (shown, "truncate-end", width)
    };
    let tree = json!({ "type": "Text", "props": { "wrap": wrap }, "children": [shown] });
    let engine = |_: usize| Vec::new();
    let context = Context { theme, engine: &engine, focused: None, frame: 0, scroll: None, fields: None };
    let dim = theme.dim_style();
    mod_render::draw(&tree, width.max(1), &context)
        .lines
        .into_iter()
        .map(|line| Line::from(line.spans.into_iter().map(|span| span.patch_style(dim)).collect::<Vec<_>>()))
        .collect()
}

pub(super) fn row_lines(row: &ModRow, width: usize, detailed: bool, fullscreen: bool, theme: &Theme, lines: &mut Vec<Line<'static>>) {
    if !lines.is_empty() {
        lines.push(Line::from(""));
    }
    let props = row.props();
    let rows = crossterm::terminal::size().map_or(24, |(_, rows)| rows);
    let input = ui::render_input(&row.component, &row.request_id, Some(&row.plugin), props.clone(), Some((width.min(u16::MAX as usize) as u16, rows, fullscreen)));
    let drawn = ui::render(input);
    let Some((tree, reached)) = drawn.and_then(|drawn| Some((drawn.tree?, drawn.props.unwrap_or_else(|| props.clone())))) else {
        lines.extend(engine_lines(&row.text, width, detailed, theme));
        return;
    };
    let text = js_string(reached.get("text"));
    let engine = move |width: usize| engine_lines(&text, width, detailed, theme);
    let context = Context { theme, engine: &engine, focused: None, frame: 0, scroll: None, fields: None };
    lines.extend(mod_render::draw_at(&tree, width.max(1), &context, Some((&row.component, &row.request_id))).lines);
}

impl App {
    pub(super) fn record_mod_selection(&self, range: super::selection::Range, text: String) {
        let request = self.mod_selection_rows.iter().find_map(|(rect, index)| {
            if !rect.contains(range.0.into()) || !rect.contains(range.1.into()) { return None; }
            let UiItem::ModRow(row) = self.items.get(*index)? else { return None };
            Some(row.request_id.as_str())
        });
        crate::mods::set_selection(text, request);
    }

    pub(super) fn service_mod_rows(&mut self) {
        for shown in rows::take_shown() {
            if let Some(row) = site_of(&shown) {
                self.items.push(UiItem::ModRow(row));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UUID: &str = "6f1c2a9e-0b7d-4e3a-9c55-1d2e3f4a5b6c";

    fn shown(name: &str, text: &str) -> ShownRow {
        ShownRow { uuid: UUID.into(), plugin_row: json!({ "plugin": "notes", "name": name }), text: text.into() }
    }

    fn text(lines: &[Line<'static>]) -> Vec<String> {
        lines.iter().map(|line| line.spans.iter().map(|span| span.content.to_string()).collect::<String>().trim_end().to_string()).collect()
    }

    #[test]
    fn a_named_row_is_a_site_at_its_component_and_only_its_own_plugin_names_it() {
        let site = site_of(&ShownRow { plugin_row: json!({ "plugin": "notes", "name": "notes.status", "data": { "n": 2 } }), ..shown("", "\u{1b}[31mbuilt\u{1b}[0m ok\u{7}") }).expect("a site");
        assert_eq!(site, ModRow { plugin: "notes".into(), component: "status".into(), request_id: format!("row:{UUID}"), text: "built ok".into(), data: Some(json!({ "n": 2 })) });
        assert_eq!(site.props(), json!({ "text": "built ok", "data": { "n": 2 } }));
        assert_eq!(site_of(&shown("other.status", "built")), None);
        assert_eq!(site_of(&shown("notes.status", " \n\t")), None);
        assert_eq!(site_of(&shown("notes.Status", "built")), None);
        assert_eq!(site_of(&ShownRow { uuid: "row-1".into(), ..shown("notes.status", "built") }), None);
    }

    #[test]
    fn an_undrawn_row_is_one_dim_line_and_the_detailed_view_wraps_it_all() {
        let theme = Theme::for_name("dark");
        let lines = engine_lines("  first line  \nsecond line", 40, false, &theme);
        assert_eq!(text(&lines), ["first line\u{2026}"]);
        assert!(lines[0].spans.iter().all(|span| span.style.fg == Some(theme.dim)), "{lines:?}");
        assert_eq!(text(&engine_lines("a long line that runs past the row", 12, false, &theme)), ["a long line\u{2026}"]);
        assert_eq!(text(&engine_lines("first line\nsecond line", 30, true, &theme)), ["first line", "second line"]);
        assert_eq!(text(&engine_lines("one two three", 16, true, &theme)), ["one", "two", "three"]);
    }

    #[test]
    fn a_mod_draws_its_named_row_from_the_rows_text_and_data() {
        let site = site_of(&ShownRow { plugin_row: json!({ "plugin": "notes", "name": "notes.status", "data": { "n": 2 } }), ..shown("", "built") }).unwrap();
        let source = "export const register = (on) => {\n  on('ui.render', { component: 'status' }, ($, e) => {\n    const { Text } = $.ui.resolve(e)\n    return Text({ children: `${e.requestId} ${e.props.text} #${e.props.data.n}` })\n  })\n}\n";
        let input = ui::render_input(&site.component, &site.request_id, Some(&site.plugin), site.props(), Some((60, 24, false)));
        let (tree, _) = crate::mods::drawn_for_test("notes", source, input);
        let tree = tree.expect("the mod drew its row");
        let theme = Theme::for_name("dark");
        let engine = |_: usize| Vec::new();
        let context = Context { theme: &theme, engine: &engine, focused: None, frame: 0, scroll: None, fields: None };
        assert_eq!(text(&mod_render::draw(&tree, 60, &context).lines), [format!("row:{UUID} built #2")]);
    }
}
