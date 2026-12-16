use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use serde_json::{json, Value};

use crate::mods::ui;

use super::mod_render::{self, Context, Drawing, Fields, Focusable};
use super::{App, UiItem};

const EXAMPLE_PROMPTS: &str = "cc-plugin-example-prompts@builtin";

fn plain_line(text: &str) -> String {
    text.chars().filter_map(|c| match c {
        '\n' | '\r' => Some(' '),
        '\t' => Some('\t'),
        c if c.is_control() => None,
        c => Some(c),
    }).collect()
}

impl App {
    pub(super) fn mod_placeholder(&self) -> String {
        let example = || {
            crate::config::enabled_builtin_plugins().contains(&EXAMPLE_PROMPTS).then(|| self.placeholder.clone()).unwrap_or_default()
        };
        let file = super::example_prompts::example_file(&self.session_id, &self.cwd);
        let props = json!({ "text": null, "sessionId": self.session_id, "file": file });
        let input = ui::render_input("Placeholder", "site:placeholder", None, props, None);
        let Some(drawn) = ui::render(input) else {
            return if crate::mods::declared() && ui::site_pending("Placeholder", "site:placeholder") { String::new() } else { example() };
        };
        match drawn.props.as_ref().map(|props| props.get("text")) {
            Some(Some(Value::String(text))) => plain_line(text),
            _ => example(),
        }
    }

    pub(super) fn mod_command_label(
        &self,
        name: &str,
        shown: &str,
        description: &str,
        columns: usize,
        (row, matched): (Style, Style),
        matches_in: &dyn Fn(&str) -> Vec<(usize, usize)>,
    ) -> Option<Vec<Span<'static>>> {
        let bare = name.trim_start_matches('/');
        let source = if crate::commands::builtin_command(bare) {
            "builtin"
        } else if bare.contains(':') {
            "plugin"
        } else {
            "user"
        };
        let mut props = json!({ "name": bare, "description": description, "source": source });
        if source == "plugin" {
            props["plugin"] = json!(bare.split(':').next().unwrap_or_default());
        }
        let input = ui::render_input("CommandRow", &format!("site:command-row:{bare}"), None, props, None);
        let tree = ui::render(input)?.tree?;
        let engine = |_: usize| Vec::new();
        let context = Context { theme: &self.theme, engine: &engine, focused: None, frame: 0, scroll: None, fields: None };
        command_label(&tree, bare, shown, columns, (row, matched), matches_in, &context)
    }
}

static RIGHT_TO_LEFT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"[\x{0590}-\x{08ff}\x{fb1d}-\x{fdff}\x{fe70}-\x{feff}\x{10800}-\x{10fff}\x{1e800}-\x{1efff}]").expect("valid regex")
});

fn command_label(
    tree: &Value,
    bare: &str,
    shown: &str,
    columns: usize,
    (row, matched_style): (Style, Style),
    matches_in: &dyn Fn(&str) -> Vec<(usize, usize)>,
    context: &Context<'_>,
) -> Option<Vec<Span<'static>>> {
    use unicode_width::UnicodeWidthStr;
    if tree.get("type").and_then(Value::as_str) != Some("Text") {
        return None;
    }
    let runs: Vec<(String, Style, bool)> = tree
        .get("children")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|child| child.get("type").and_then(Value::as_str) == Some("Text"))
        .map(|child| {
            let text = match child.get("children").and_then(|children| children.get(0)) {
                Some(Value::String(text)) => text.clone(),
                Some(other) => other.to_string(),
                None => "undefined".to_string(),
            };
            let props = child.get("props");
            let marked = props.is_some_and(|props| props.get("backgroundColor").is_some_and(|value| !value.is_null()) || props.get("inverse") == Some(&Value::Bool(true)));
            let drawn = mod_render::draw(child, 1000, context);
            let style = drawn.lines.first().and_then(|line| line.spans.first()).map(|span| span.style).unwrap_or_default();
            let colored = props.and_then(|props| props.get("color")).is_some_and(|value| !value.is_null());
            (text, if colored { style } else { row.patch(style) }, marked)
        })
        .collect();
    let label: String = runs.iter().map(|(text, _, _)| text.as_str()).collect();
    let spells = label.strip_prefix('/').unwrap_or(&label) == bare && shown.starts_with(&format!("/{bare}")) && !runs.iter().any(|(_, _, marked)| *marked);
    let rest = if spells { shown[bare.len() + 1..].to_string() } else { format!(" {shown}") };
    let room = columns as isize - rest.width() as isize;
    if room < (if spells { label.width() as isize } else { 1 }) || RIGHT_TO_LEFT.is_match(&label) {
        return None;
    }
    let styled: Vec<(char, Style)> = runs.iter().flat_map(|(text, style, _)| text.chars().map(move |c| (c, *style))).collect();
    let room = room as usize;
    let cut: Vec<(char, Style)> = if label.width() <= room {
        styled
    } else {
        let mut used = 0;
        let mut kept = Vec::new();
        for (c, style) in &styled {
            let wide = unicode_width::UnicodeWidthChar::width(*c).unwrap_or(0);
            if used + wide + 1 > room {
                kept.push(('\u{2026}', *style));
                break;
            }
            used += wide;
            kept.push((*c, *style));
        }
        kept
    };
    let whole: String = cut.iter().map(|(c, _)| *c).chain(rest.chars()).collect();
    let from = if spells { 0 } else { cut.len() + 1 };
    let matched = matches_in(&whole.chars().skip(from).collect::<String>());
    let bold = |index: usize| index >= from && matched.iter().any(|(start, end)| *start <= index - from && index - from < *end);
    let mut spans: Vec<Span<'static>> = Vec::new();
    for (index, c) in whole.chars().enumerate() {
        // `{ dimColor: false, weight: "bold" }` over a match: a label run
        // keeps its colour, the row's own text takes its matched style.
        let style = match (cut.get(index), bold(index)) {
            (Some((_, style)), true) => style.add_modifier(ratatui::style::Modifier::BOLD),
            (Some((_, style)), false) => *style,
            (None, true) => matched_style,
            (None, false) => row,
        };
        match spans.last_mut() {
            Some(last) if last.style == style => last.content.to_mut().push(c),
            _ => spans.push(Span::styled(c.to_string(), style)),
        }
    }
    Some(spans)
}

fn ask_props(tool: &str, input: &Value, tool_use_id: &str, reason: Option<&str>) -> Value {
    let mut props = json!({ "tool": tool, "input": input, "tool_use_id": tool_use_id });
    if let Some(reason) = reason.filter(|reason| !reason.is_empty()) {
        props["reason"] = json!(reason);
    }
    props
}

impl App {
    pub(super) fn mod_ask_lines(&self, width: u16) -> Vec<Line<'static>> {
        let Some(prompt) = &self.permission else { return Vec::new() };
        if prompt.ask.is_some() {
            return Vec::new();
        }
        let Some(tool_use_id) = self.items.iter().rev().find_map(|item| match item {
            UiItem::Tool { id, name, input, result: None, .. } if *name == prompt.tool && *input == prompt.input => Some(id.clone()),
            _ => None,
        }) else {
            return Vec::new();
        };
        let props = ask_props(&prompt.tool, &prompt.input, &tool_use_id, prompt.dialog.asked_reason.as_deref());
        let rows = crossterm::terminal::size().map_or(24, |(_, rows)| rows);
        let input = ui::render_input("Ask", &format!("site:ask:{tool_use_id}"), None, props, Some((width, rows, self.fullscreen)));
        let Some(tree) = ui::render(input).and_then(|drawn| drawn.tree) else { return Vec::new() };
        let engine = |_: usize| Vec::new();
        let context = Context { theme: &self.theme, engine: &engine, focused: None, frame: 0, scroll: None, fields: None };
        mod_render::draw(&tree, width as usize, &context).lines
    }
}

pub(super) const ABOVE_PROMPT: &str = "above-prompt";
const KEPT_COLUMNS: usize = 5;

#[derive(Default)]
pub(super) struct Band {
    pub collapsed: bool,
    pub focus: Option<usize>,
    pub offset: usize,
    pub drawn: bool,
    pub focusables: Vec<Focusable>,
    pub fields: Fields,
    pub tree_rows: usize,
    pub window_rows: usize,
    pub max_offset: usize,
    held: Option<(usize, usize, usize, usize)>,
}

impl Band {
    pub(super) fn focused(&self) -> Option<&Focusable> {
        self.focus.and_then(|ring| self.focusables.get(ring))
    }
}

static BAND: std::sync::LazyLock<std::sync::Mutex<Band>> = std::sync::LazyLock::new(Default::default);

pub(super) fn band() -> std::sync::MutexGuard<'static, Band> {
    BAND.lock().unwrap_or_else(|error| error.into_inner())
}

fn band_window(budget: usize, tree_rows: usize) -> (usize, bool, usize) {
    let has_cue = tree_rows > budget;
    let window = if has_cue { budget.saturating_sub(1) } else { budget };
    (window, has_cue, tree_rows.saturating_sub(window))
}

pub(super) fn scroll_cue(above: usize, below: usize) -> String {
    [(above, "\u{2191}"), (below, "\u{2193}")]
        .iter()
        .filter(|(rows, _)| *rows > 0)
        .map(|(rows, arrow)| format!("{arrow} {rows} more"))
        .collect::<Vec<_>>()
        .join(" \u{b7} ")
}

fn band_lines(drawing: Option<Drawing>, columns: usize, budget: usize, offset: usize, shortcut: &str, dim: Style) -> (Vec<Line<'static>>, usize, usize, usize) {
    let Some(drawing) = drawing else {
        let text = format!("\u{25b8} plugin panel hidden \u{b7} {shortcut} or click to show");
        return (vec![Line::from(Span::styled(super::option_list::truncate(&text, columns), dim))], 0, 0, 0);
    };
    let tree_rows = drawing.lines.len();
    let (window, has_cue, max_offset) = band_window(budget, tree_rows);
    let offset = offset.min(max_offset);
    let mut lines: Vec<Line<'static>> = drawing.lines.into_iter().skip(offset).take(window).collect();
    if let Some(top) = lines.first_mut() {
        let room = columns.saturating_sub(4);
        let used = top.width();
        if used <= room {
            top.spans.push(Span::raw(" ".repeat(room - used)));
            top.spans.push(Span::styled("[-]", dim));
        }
    }
    if has_cue {
        lines.push(Line::from(Span::styled(super::option_list::truncate(&scroll_cue(offset, max_offset - offset), columns), dim)));
    }
    (lines, tree_rows, window, max_offset)
}

impl App {
    pub(super) fn mod_beside_prompt(&self, area: Rect, picker_open: bool) -> mod_render::PromptCells {
        if !self.fullscreen || !crate::mods::declared() || picker_open || self.help_menu || self.dialog_active()
            || band().collapsed || super::panel::screen_reader_mode()
        {
            return mod_render::PromptCells::default();
        }
        let (max_columns, float_rows, float_columns) = mod_render::prompt_limits(area);
        let props = json!({
            "maxColumns": max_columns,
            "floatRows": float_rows,
            "floatColumns": float_columns,
            "isWorking": self.streaming,
            "view": ui::view_props(true, self.scroll, self.max_scroll, super::teams_view::viewed_agent(self)),
        });
        let input = ui::render_input("BesidePrompt", "site:beside-prompt", None, props, Some((area.width, area.height, true)));
        let Some(tree) = ui::render(input).and_then(|drawn| drawn.tree) else {
            return mod_render::PromptCells::default();
        };
        let engine = |_: usize| Vec::new();
        let context = Context { theme: &self.theme, engine: &engine, focused: None, frame: 0, scroll: None, fields: None };
        mod_render::PromptCells::measure(&tree, area, max_columns, &context)
    }

    pub(super) fn sync_observer(&mut self) {
        if !crate::mods::you_should_know::enabled() {
            self.observer = None;
        } else if !self.observer.as_ref().is_some_and(|observer| observer.belongs_to(&self.session_id)) {
            self.observer = match crate::mods::you_should_know::Observer::load(&self.session_id) {
                Ok(observer) => Some(Box::new(observer)),
                Err(error) => { crate::skills::debug_log_line(&error); None }
            };
        }
    }

    pub(super) async fn service_observer(&mut self) {
        let Some(observer) = self.observer.as_mut() else { return };
        if !observer.belongs_to(&self.session_id) {
            self.sync_observer();
            return;
        }
        if observer.recheck <= std::time::Instant::now() {
            if !crate::mods::you_should_know::enabled() {
                self.observer = None;
                super::frame_clock::changed();
                return;
            }
            observer.recheck = std::time::Instant::now() + std::time::Duration::from_secs(4);
        }
        match observer.service(&self.rt).await {
            Ok(true) => super::frame_clock::changed(),
            Ok(false) => {}
            Err(error) => crate::skills::debug_log_line(&error),
        }
        if let Some(deadline) = observer.deadline() { super::frame_clock::pass_at(deadline); }
    }

    pub(super) fn press_band_button(&mut self, plugin: &str, key: &str) {
        use crate::mods::you_should_know::{Action, ID};
        if plugin != ID {
            ui::press(plugin, key, "AbovePrompt", ABOVE_PROMPT, None);
            return;
        }
        if self.dialog_active() { return }
        let Some(observer) = self.observer.as_mut() else { return };
        match observer.press(&self.rt, key, !self.input.text.trim().is_empty()) {
            Ok(Action::Fill(text)) => self.input.set(text),
            Ok(Action::Notice(text)) => self.push_notice(text),
            Ok(Action::Changed) => {}
            Err(error) => crate::skills::debug_log_line(&error),
        }
        super::frame_clock::changed();
    }

    pub(super) fn mod_above_prompt_lines(&self, width: u16, rows: u16, survey: bool) -> Vec<Line<'static>> {
        if self.observer.is_none() && !crate::mods::declared() {
            return Vec::new();
        }
        if crate::mods::declared() { super::frame_clock::live(); }
        let columns = width as usize;
        let (collapsed, offset) = { let band = band(); (band.collapsed, band.offset) };
        let note = self.observer.as_ref().and_then(|observer| observer.tree(survey, self.streaming, !collapsed && offset == 0));
        let tree = note.or_else(|| {
            if !crate::mods::declared() { return None }
            let props = json!({
                "hasSurvey": survey,
                "isCollapsed": collapsed,
                "isWorking": self.streaming,
                "maxRows": rows,
                "bodyColumns": columns.saturating_sub(KEPT_COLUMNS),
                "scroll": { "offset": 0, "bodyRows": (rows as usize).saturating_sub(1) },
                "view": ui::view_props(self.fullscreen, self.scroll, self.max_scroll, super::teams_view::viewed_agent(self)),
            });
            let input = ui::render_input("AbovePrompt", ABOVE_PROMPT, None, props, Some((width, rows, self.fullscreen)));
            ui::render(input)?.tree.filter(|tree| tree.get("type").and_then(Value::as_str) != Some("engine"))
        });
        let mut band = band();
        band.drawn = tree.is_some();
        let Some(tree) = tree else {
            band.focus = None;
            band.focusables.clear();
            band.fields.focus(None);
            return Vec::new();
        };
        let shortcut = crate::keybindings::shortcut("abovePrompt:toggle", "Chat", "ctrl+x ctrl+a");
        let draw = |band: &Band| {
            let focused = band.focused().map(|field| field.key.clone());
            let engine = |_: usize| Vec::new();
            let context = Context { theme: &self.theme, engine: &engine, focused: focused.as_deref(), frame: super::mod_panes::spinner_frame(), scroll: None, fields: Some(&band.fields) };
            mod_render::draw_at(&tree, columns.saturating_sub(KEPT_COLUMNS).max(1), &context, Some(("AbovePrompt", ABOVE_PROMPT)))
        };
        let focused = band.focused().cloned();
        band.fields.focus(focused.as_ref());
        let mut drawing = (!band.collapsed).then(|| draw(&band));
        let dropped = match drawing.as_ref() {
            Some(drawing) => band.fields.drawn(&drawing.focusables),
            None => false,
        };
        if dropped {
            drawing = Some(draw(&band));
        }
        band.focusables = drawing.as_ref().map(|drawing| drawing.focusables.clone()).unwrap_or_default();
        if band.focusables.is_empty() {
            band.focus = None;
        } else if let Some(ring) = band.focus {
            band.focus = Some(ring.min(band.focusables.len() - 1));
        }
        // `Kt + ar`: an open Select's list adds its rows to the budget.
        let focused = band.focused().cloned();
        band.fields.focus(focused.as_ref());
        let budget = rows as usize + band.fields.open_rows(focused.as_ref());
        if let Some(drawing) = drawing.as_ref() {
            let (window, _, max_offset) = band_window(budget, drawing.lines.len());
            let held = drawing.focus_span.filter(|_| band.focus.is_some()).map(|(top, bottom)| (top, bottom, window, band.focus.unwrap_or(0)));
            if held.is_some() && held != band.held {
                let (top, bottom, ..) = held.expect("a held element");
                band.offset = mod_render::nearest_offset(band.offset, window, top, bottom).min(max_offset);
            }
            band.held = held;
        }
        let (lines, tree_rows, window, max_offset) = band_lines(drawing, columns, budget, band.offset, &shortcut, self.theme.dim_style());
        band.offset = band.offset.min(max_offset);
        (band.tree_rows, band.window_rows, band.max_offset) = (tree_rows, window, max_offset);
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_placeholder_is_one_plain_line() {
        assert_eq!(plain_line("ask\naway\t\u{1b}now"), "ask away\tnow");
    }

    fn text(lines: &[Line<'static>]) -> Vec<String> {
        lines.iter().map(|line| line.spans.iter().map(|span| span.content.to_string()).collect::<String>().trim_end().to_string()).collect()
    }

    #[test]
    fn an_ask_mod_reads_the_prompts_tool_input_id_and_reason_and_draws_above_it() {
        assert_eq!(ask_props("Bash", &json!({ "command": "ls" }), "toolu_1", Some("")), json!({ "tool": "Bash", "input": { "command": "ls" }, "tool_use_id": "toolu_1" }));
        let props = ask_props("Bash", &json!({ "command": "rm -rf build" }), "toolu_9", Some("Claude requested permissions to use Bash, but you haven't granted it yet."));
        let source = "export const register = (on) => {\n  on('ui.render', { component: 'Ask' }, ($, e) => {\n    const { Text } = $.ui.resolve(e)\n    return Text({ children: `${e.requestId} ${e.props.tool} ${e.props.input.command} ${e.props.tool_use_id} ${e.props.reason.length > 0}` })\n  })\n}\n";
        let input = ui::render_input("Ask", "site:ask:toolu_9", None, props, Some((60, 24, false)));
        let (tree, _) = crate::mods::drawn_for_test("askmod", source, input);
        let tree = tree.expect("the mod drew above the prompt");
        let theme = super::super::markdown::Theme::for_name("dark");
        let engine = |_: usize| Vec::new();
        let context = Context { theme: &theme, engine: &engine, focused: None, frame: 0, scroll: None, fields: None };
        assert_eq!(text(&mod_render::draw(&tree, 60, &context).lines), ["site:ask:toolu_9 Bash rm -rf build toolu_9 true"]);
    }

    #[test]
    fn a_placeholder_mod_sets_the_empty_prompts_example_line() {
        let source = "export const register = (on) => {\n  on('ui.render', { component: 'Placeholder' }, ($, e, next) => next({ ...e, props: { ...e.props, text: `Try \"ship ${e.props.sessionId}\"\\nnow` } }))\n}\n";
        let input = ui::render_input("Placeholder", "site:placeholder", None, json!({ "text": null, "sessionId": "s1", "file": null }), None);
        let (drawn, _) = crate::mods::drawing_for_test("placeholdermod", source, input);
        let text = drawn.props.as_ref().and_then(|props| props.get("text")).and_then(Value::as_str).map(plain_line);
        assert_eq!(text.as_deref(), Some("Try \"ship s1\" now"));
    }

    #[test]
    fn the_band_windows_a_tall_drawing_under_its_cue_and_hidden_leaves_one_line() {
        let text = |lines: &[Line<'static>]| lines.iter().map(|line| line.spans.iter().map(|span| span.content.to_string()).collect::<String>()).collect::<Vec<_>>();
        let drawing = || Drawing { lines: (1..=5).map(|row| Line::from(format!("row {row}"))).collect(), focusables: Vec::new(), scroll_rows: None, focus_span: None };
        let dim = super::super::markdown::Theme::for_name("dark").dim_style();
        let (lines, rows, window, furthest) = band_lines(Some(drawing()), 20, 3, 0, "ctrl+x ctrl+a", dim);
        assert_eq!(lines[0].spans.last().unwrap().style, dim);
        assert_eq!((rows, window, furthest), (5, 2, 3));
        assert_eq!(text(&lines), ["row 1           [-]", "row 2", "\u{2193} 3 more"]);
        let (lines, ..) = band_lines(Some(drawing()), 20, 3, 1, "ctrl+x ctrl+a", dim);
        assert_eq!(text(&lines)[2], "\u{2191} 1 more \u{b7} \u{2193} 2 more");
        let (lines, _, window, furthest) = band_lines(Some(drawing()), 20, 10, 0, "ctrl+x ctrl+a", dim);
        assert_eq!((lines.len(), window, furthest), (5, 10, 0));
        let (lines, ..) = band_lines(None, 80, 10, 0, "ctrl+x ctrl+a", dim);
        assert_eq!(text(&lines), ["\u{25b8} plugin panel hidden \u{b7} ctrl+x ctrl+a or click to show"]);
        assert_eq!(lines[0].spans[0].style, dim);
        let (lines, ..) = band_lines(None, 20, 10, 0, "ctrl+x ctrl+a", dim);
        assert_eq!(text(&lines), ["\u{25b8} plugin panel hidd\u{2026}"]);
    }

    #[test]
    fn a_command_label_takes_the_name_or_leads_the_row_and_gives_way_when_it_cannot_fit() {
        let theme = super::super::markdown::Theme::for_name("dark");
        let engine = |_: usize| Vec::new();
        let context = Context { theme: &theme, engine: &engine, focused: None, frame: 0, scroll: None, fields: None };
        let run = |text: &str| json!({ "type": "Text", "props": {}, "children": [text] });
        let label = |text: &str| json!({ "type": "Text", "props": {}, "children": [run(text)] });
        let none = |_: &str| Vec::new();
        let plain = |spans: Option<Vec<Span<'static>>>| spans.map(|spans| spans.iter().map(|span| span.content.to_string()).collect::<String>());
        let draw = |tree: &Value, shown: &str, columns: usize| plain(command_label(tree, "deploy", shown, columns, (Style::default(), Style::default()), &none, &context));
        assert_eq!(draw(&label("/deploy"), "/deploy (ship)", 30).as_deref(), Some("/deploy (ship)"));
        assert_eq!(draw(&label("ship it"), "/deploy", 30).as_deref(), Some("ship it /deploy"));
        assert_eq!(draw(&label("shipping it now"), "/deploy", 14).as_deref(), Some("shipp\u{2026} /deploy"));
        assert_eq!(draw(&label("x"), "/deploy", 8), None);
        assert_eq!(draw(&json!({ "type": "Box", "props": {}, "children": [run("x")] }), "/deploy", 30), None);
        assert_eq!(draw(&label("\u{5e9}\u{5dc}\u{5d5}\u{5dd}"), "/deploy", 30), None);
        let matches = |text: &str| if text == "/deploy" { vec![(1, 4)] } else { Vec::new() };
        let drawn = command_label(&label("go"), "deploy", "/deploy", 30, (Style::default(), Style::default().add_modifier(ratatui::style::Modifier::BOLD)), &matches, &context).unwrap();
        assert!(drawn.iter().any(|span| span.content == "dep" && span.style.add_modifier.contains(ratatui::style::Modifier::BOLD)), "{drawn:?}");
    }
}
