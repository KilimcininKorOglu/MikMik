use std::collections::HashMap;
use std::sync::Mutex;

use ratatui::text::Line;
use serde_json::{json, Value};

use crate::mods::ui;

use super::markdown::{self, Fence, Theme};
use super::mod_render::{self, Context};

const SITE: &str = "site:code-block";
const MOST_SOURCE: usize = 20000;

pub(super) fn language(info: &str) -> String {
    info.trim_start().split(char::is_whitespace).next().unwrap_or_default().to_lowercase()
}

pub(super) fn request_id(language: &str, source: &str, n: usize) -> String {
    format!("{}{n}", stem(language, source))
}

fn stem(language: &str, source: &str) -> String {
    let seed = crate::turn_reminders::bun_hash(language, 0);
    format!("{SITE}:{}:", crate::turn_reminders::bun_hash(source, seed))
}

pub(super) fn open_request_id(lead: &[&str], info: &str) -> String {
    let place = format!("{}\n```{info}", lead.join("\n"));
    let high = crate::turn_reminders::bun_hash(&place, 0);
    let low = crate::turn_reminders::bun_hash(&place, high);
    let hex = format!("{high:016x}{low:016x}");
    format!("{SITE}:open:{}-{}-4{}-{}-{}", &hex[0..8], &hex[8..12], &hex[13..16], &hex[16..20], &hex[20..32])
}

static OPEN_DRAWN: Mutex<Option<HashMap<String, (Value, Value, Value)>>> = Mutex::new(None);

fn open_drawn<T>(f: impl FnOnce(&mut HashMap<String, (Value, Value, Value)>) -> T) -> T {
    f(OPEN_DRAWN.lock().unwrap_or_else(|error| error.into_inner()).get_or_insert_with(HashMap::new))
}

pub(super) fn verdict(tree: Option<&Value>, props: Option<&Value>, asked: &Value) -> Option<bool> {
    let tree = tree?;
    if tree.get("type").and_then(Value::as_str) != Some("engine") {
        return Some(true);
    }
    let reached = props.unwrap_or(asked);
    Some(asked["isClosed"] == Value::Bool(true) && (reached.get("language") != asked.get("language") || reached.get("source") != asked.get("source")))
}

pub(super) fn drawn_rows(tree: &Value, reached: &Value, asked: &Value, info: &str, width: usize, theme: &Theme, syntax: bool) -> Vec<Line<'static>> {
    let source = reached.get("source").and_then(Value::as_str).unwrap_or_default().to_string();
    let reached_language = reached.get("language").and_then(Value::as_str).unwrap_or_default();
    let label = if reached.get("language") == asked.get("language") { info.to_string() } else { language(reached_language) };
    let engine = move |_: usize| {
        let code: Vec<&str> = source.lines().collect();
        markdown::fence_rows(&label, &code, theme, syntax)
    };
    let context = Context { theme, engine: &engine, focused: None, frame: 0, scroll: None, fields: None };
    mod_render::draw(tree, width.max(1), &context).lines
}

pub(super) struct Sites<'a> {
    seen: HashMap<String, usize>,
    width: usize,
    viewport: (u16, u16, bool),
    theme: &'a Theme,
    syntax: bool,
    streaming: bool,
}

impl<'a> Sites<'a> {
    pub(super) fn new(width: usize, fullscreen: bool, theme: &'a Theme, syntax: bool, streaming: bool) -> Sites<'a> {
        let rows = crossterm::terminal::size().map_or(24, |(_, rows)| rows);
        Sites { seen: HashMap::new(), width, viewport: (width.min(u16::MAX as usize) as u16, rows, fullscreen), theme, syntax, streaming }
    }

    pub(super) fn rows(&mut self, fence: &Fence<'_>) -> Option<Vec<Line<'static>>> {
        let source = fence.code.join("\n");
        if source.chars().count() > MOST_SOURCE {
            return None;
        }
        let language = language(fence.info);
        let open_id = open_request_id(fence.lead, fence.info);
        if !fence.closed {
            if !self.streaming {
                return None;
            }
            let props = json!({ "language": language, "source": "", "isClosed": false });
            let drawn = ui::render(ui::render_input("CodeBlock", &open_id, None, props.clone(), Some(self.viewport)))?;
            if verdict(drawn.tree.as_ref(), drawn.props.as_ref(), &props) != Some(true) {
                return None;
            }
            let tree = drawn.tree?;
            let reached = drawn.props.unwrap_or_else(|| props.clone());
            let rows = drawn_rows(&tree, &reached, &props, fence.info, self.width, self.theme, self.syntax);
            open_drawn(|open| open.insert(open_id, (tree, reached, props)));
            return Some(rows);
        }
        let stem = stem(&language, &source);
        let n = self.seen.entry(stem.clone()).or_insert(0);
        let id = format!("{stem}{n}");
        *n += 1;
        let props = json!({ "language": language, "source": source, "isClosed": true });
        let drawn = ui::render(ui::render_input("CodeBlock", &id, None, props.clone(), Some(self.viewport)));
        match drawn.as_ref().and_then(|drawn| verdict(drawn.tree.as_ref(), drawn.props.as_ref(), &props)) {
            Some(true) => {
                open_drawn(|open| open.remove(&open_id));
                let drawn = drawn?;
                let reached = drawn.props.as_ref().unwrap_or(&props);
                Some(drawn_rows(drawn.tree.as_ref()?, reached, &props, fence.info, self.width, self.theme, self.syntax))
            }
            Some(false) => {
                open_drawn(|open| open.remove(&open_id));
                None
            }
            // While the closed fence waits for its answer, what a mod drew
            // over the open one stands.
            None => open_drawn(|open| open.get(&open_id).map(|(tree, reached, asked)| drawn_rows(tree, reached, asked, fence.info, self.width, self.theme, self.syntax))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_language_is_the_info_strings_first_word_lower_cased() {
        assert_eq!(language("  Mermaid title=x"), "mermaid");
        assert_eq!(language(""), "");
    }

    #[test]
    fn a_fences_request_id_names_its_language_and_code_and_counts_repeats() {
        let first = request_id("mermaid", "graph TD", 0);
        assert!(first.starts_with("site:code-block:") && first.ends_with(":0"), "{first}");
        assert_eq!(request_id("mermaid", "graph TD", 1), format!("{}1", first.trim_end_matches('0')));
        assert_ne!(request_id("dot", "graph TD", 0), first);
        assert_ne!(request_id("mermaid", "graph LR", 0), first);
    }

    #[test]
    fn an_open_fence_is_asked_under_one_id_per_place_and_drawn_only_by_a_mods_tree() {
        let id = open_request_id(&["intro", ""], "mermaid");
        let shape = id.strip_prefix("site:code-block:open:").expect("open stem");
        assert_eq!(shape.split('-').map(str::len).collect::<Vec<_>>(), [8, 4, 4, 4, 12], "{id}");
        assert_eq!(open_request_id(&["intro", ""], "mermaid"), id);
        assert_ne!(open_request_id(&["other", ""], "mermaid"), id);
        assert_ne!(open_request_id(&["intro", ""], "dot"), id);
        let asked = json!({ "language": "mermaid", "source": "", "isClosed": false });
        let engine = json!({ "type": "engine", "ref": "engine" });
        assert_eq!(verdict(Some(&engine), Some(&json!({ "language": "mermaid", "source": "x", "isClosed": false })), &asked), Some(false));
        assert_eq!(verdict(Some(&json!({ "type": "Text", "props": {}, "children": ["drawing\u{2026}"] })), None, &asked), Some(true));
        let theme = Theme::for_name("dark");
        let mut leads = Vec::new();
        markdown::render_with_fences("intro\n\n```mermaid\ngraph TD", &theme, false, &mut |fence| {
            leads.push((fence.lead.join("|"), fence.closed));
            None
        });
        assert_eq!(leads, [("intro|".to_string(), false)]);
    }

    #[test]
    fn only_a_mods_own_tree_or_changed_props_draw_a_closed_fence() {
        let asked = json!({ "language": "mermaid", "source": "graph TD", "isClosed": true });
        let engine = json!({ "type": "engine", "ref": "engine" });
        assert_eq!(verdict(None, None, &asked), None);
        assert_eq!(verdict(Some(&engine), Some(&asked), &asked), Some(false));
        assert_eq!(verdict(Some(&engine), Some(&json!({ "language": "mermaid", "source": "graph LR", "isClosed": true })), &asked), Some(true));
        assert_eq!(verdict(Some(&json!({ "type": "Text", "props": {}, "children": ["diagram"] })), None, &asked), Some(true));
    }

    #[test]
    fn a_drawn_fence_replaces_the_fences_rows_and_a_pass_keeps_them() {
        let theme = Theme::for_name("dark");
        let text = |lines: &[Line<'static>]| lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>()).collect::<Vec<_>>();
        let asked = json!({ "language": "mermaid", "source": "graph TD", "isClosed": true });
        let own = json!({ "type": "Text", "props": {}, "children": ["[diagram]"] });
        assert_eq!(text(&drawn_rows(&own, &asked, &asked, "mermaid", 40, &theme, false)), ["[diagram]"]);
        let reached = json!({ "language": "mermaid", "source": "one\ntwo", "isClosed": true });
        let engine = json!({ "type": "engine", "ref": "engine" });
        let rows = text(&drawn_rows(&engine, &reached, &asked, "mermaid", 40, &theme, false));
        assert!(rows.iter().any(|row| row.contains("one")) && rows.iter().any(|row| row.contains("two")), "{rows:?}");
        let plain = markdown::render("```rust\nlet x = 1;\n```\nafter", &theme, false);
        let passed = markdown::render_with_fences("```rust\nlet x = 1;\n```\nafter", &theme, false, &mut |_| None);
        assert_eq!(plain, passed);
        let replaced = markdown::render_with_fences("```mermaid\ngraph TD\n```\nafter", &theme, false, &mut |fence| {
            assert!(fence.closed);
            assert_eq!((fence.info, fence.code), ("mermaid", &["graph TD"][..]));
            Some(vec![Line::from("[diagram]")])
        });
        let rows: Vec<String> = replaced.iter().map(|(line, _)| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect();
        assert_eq!(rows, ["[diagram]", "after"]);
    }
}
