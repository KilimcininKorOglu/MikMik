use ratatui::style::{Modifier, Style};
use serde_json::{Map, Value};

use super::markdown::Theme;
use crate::mods::prompt_box;
use crate::mods::prompt_paint::Run;

#[derive(Debug, PartialEq)]
pub(super) struct Painted {
    pub display: Vec<char>,
    pub origin: Vec<Result<usize, Style>>,
    pub styles: Vec<Option<Style>>,
    pub cursor: usize,
}

pub(super) fn run_style(style: &Map<String, Value>, theme: &Theme) -> Style {
    let mut out = Style::default();
    let named = |key: &str| style.get(key).and_then(Value::as_str).and_then(|name| super::mod_render::color(name, theme));
    if let Some(fg) = named("color") {
        out = out.fg(fg);
    }
    if let Some(bg) = named("backgroundColor") {
        out = out.bg(bg);
    }
    let on = |key: &str| style.get(key).and_then(Value::as_bool);
    if on("dimColor") == Some(true) {
        out = out.patch(theme.dim_style());
    }
    for (key, modifier) in [("bold", Modifier::BOLD), ("italic", Modifier::ITALIC), ("underline", Modifier::UNDERLINED), ("strikethrough", Modifier::CROSSED_OUT)] {
        match on(key) {
            Some(true) => out = out.add_modifier(modifier),
            Some(false) => out = out.remove_modifier(modifier),
            None => {}
        }
    }
    out
}

pub(super) fn layout(text: &str, chars: &[char], cursor: usize, after: bool, runs: &[Run], theme: &Theme) -> Option<Painted> {
    if runs.is_empty() {
        return None;
    }
    // Normalized style ranges are disjoint. Virtual text can fall inside one,
    // so it needs its own forward UTF-16 cursor.
    let offsets = || {
        let (mut index, mut units) = (0, 0);
        move |target: usize| {
            while let Some(c) = chars.get(index) {
                let end = units + c.len_utf16();
                if end > target {
                    break;
                }
                units = end;
                index += 1;
            }
            index
        }
    };
    let mut at = offsets();
    let mut styles = vec![None; chars.len()];
    for run in runs.iter().filter(|run| run.end > run.start) {
        styles[at(run.start)..at(run.end)].fill(Some(run_style(&run.style, theme)));
    }
    let mut at = offsets();
    let virtuals: Vec<(usize, &str, Style)> = runs
        .iter()
        .filter(|run| run.start == run.end && !text.is_empty())
        .filter_map(|run| Some((at(run.start), run.virtual_text.as_deref()?, run_style(&run.style, theme))))
        .collect();
    let mut display = Vec::with_capacity(chars.len());
    let mut origin = Vec::with_capacity(chars.len());
    let mut next = virtuals.iter().peekable();
    let mut before = 0;
    for index in 0..=chars.len() {
        while let Some((_, text, style)) = next.next_if(|(at, _, _)| *at == index) {
            let start = display.len();
            display.extend(text.chars());
            origin.resize(display.len(), Err(*style));
            if index < cursor || (after && index == cursor) {
                before += display.len() - start;
            }
        }
        if let Some(c) = chars.get(index) {
            display.push(*c);
            origin.push(Ok(index));
        }
    }
    if !virtuals.is_empty() {
        let shown: String = display.iter().collect();
        if crate::unicode_norm::nfc(text) != text || crate::unicode_norm::nfc(&shown) != shown {
            return Some(Painted { display: chars.to_vec(), origin: (0..chars.len()).map(Ok).collect(), styles, cursor });
        }
    }
    Some(Painted { display, origin, styles, cursor: cursor + before })
}

impl super::App {
    pub(super) fn painted_composer(&self, chars: &[char]) -> Option<Painted> {
        let text = &self.input.text;
        let runs = crate::mods::prompt_paint::shown(text, prompt_box::utf16_offset(text, self.input.cursor));
        let after = self.vim_enabled && self.vim.mode() != super::vim::VimMode::Insert;
        layout(text, chars, self.input.cursor, after, &runs, &self.theme)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run(start: usize, end: usize, style: Value, virtual_text: Option<&str>) -> Run {
        Run { start, end, style: style.as_object().cloned().unwrap_or_default(), virtual_text: virtual_text.map(str::to_string) }
    }

    #[test]
    fn virtuals_inside_a_style_use_utf16_offsets_and_scalar_caret_positions() {
        let theme = Theme::for_name("dark");
        let text = "a😀bc";
        let chars: Vec<_> = text.chars().collect();
        let runs = [
            run(0, 4, json!({"bold": true}), None),
            run(1, 1, json!({}), Some("界")),
            run(3, 3, json!({}), Some("😀")),
            run(3, 3, json!({}), Some("!")),
        ];
        let painted = layout(text, &chars, 2, true, &runs, &theme).unwrap();
        assert_eq!(painted.display.iter().collect::<String>(), "a界😀😀!bc");
        assert_eq!(painted.cursor, 5);
        assert_eq!(painted.origin[5], Ok(2));
        assert!(painted.styles[2].unwrap().add_modifier.contains(Modifier::BOLD));
        assert_eq!(painted.styles[3], None);
    }

    #[test]
    fn virtual_text_is_drawn_beside_the_draft_and_the_caret_steps_around_it() {
        let theme = Theme::for_name("dark");
        let text = "ship it";
        let chars: Vec<char> = text.chars().collect();
        let runs = [run(0, 4, json!({ "color": "warning", "bold": true }), None), run(4, 4, json!({ "dimColor": true }), Some(" (to prod)"))];
        let painted = layout(text, &chars, 4, false, &runs, &theme).expect("painted");
        assert_eq!(painted.display.iter().collect::<String>(), "ship (to prod) it");
        assert_eq!(painted.cursor, 4, "before the virtual text");
        assert_eq!(painted.origin[4], Err(theme.dim_style()));
        assert_eq!(painted.origin[14], Ok(4), "the draft's space follows the virtual text");
        assert_eq!(painted.styles[0], Some(Style::default().fg(theme.warning).add_modifier(Modifier::BOLD)));
        assert_eq!(painted.styles[4], None);
        let normal = layout(text, &chars, 4, true, &runs, &theme).expect("painted");
        assert_eq!(normal.cursor, 14, "NORMAL mode's caret is after it");
        assert_eq!(layout(text, &chars, 0, false, &[], &theme), None);
        let empty = layout("", &[], 0, false, &runs[1..], &theme).expect("painted");
        assert!(empty.display.is_empty());
    }
}
