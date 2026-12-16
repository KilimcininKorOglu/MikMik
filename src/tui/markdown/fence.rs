use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::hljs::{self, Block};

const MESSAGE_WORK: f64 = 4096.0 + 50_000.0 * 24.0;

pub(super) const STOPS_HERE: &str = "Syntax highlighting stops here. This message has more code than is highlighted at once.";

const CACHED_BLOCKS: usize = 500;

#[derive(Clone)]
pub(super) struct Fences {
    left: f64,
    stopped: bool,
    colour: bool,
}

impl Fences {
    pub(super) fn new(colour: bool) -> Fences {
        Fences { left: MESSAGE_WORK, stopped: false, colour }
    }

    pub(super) fn for_terminal() -> Fences {
        static COLOUR: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
            crate::bg_rv::background_session() || crate::daemon_client::claude_color_level(std::io::IsTerminal::is_terminal(&std::io::stdout())) > 0
        });
        Fences::new(*COLOUR)
    }

    pub(super) fn rows(&mut self, info: &str, code: &[&str], syntax: bool, light: bool) -> Vec<Line<'static>> {
        self.rows_kept(info, code, syntax, light, true)
    }

    pub(super) fn open_rows(&mut self, info: &str, code: &[&str], syntax: bool, light: bool) -> Vec<Line<'static>> {
        self.rows_kept(info, code, syntax, light, false)
    }

    fn rows_kept(&mut self, info: &str, code: &[&str], syntax: bool, light: bool, keep: bool) -> Vec<Line<'static>> {
        let dim = Style::default().add_modifier(Modifier::DIM);
        let lead = info.find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '+' | '#' | '-'))).map_or(info, |end| &info[..end]);
        let supported = syntax && hljs::supports(info);
        let language = if supported {
            info
        } else if syntax && !lead.is_empty() && hljs::supports(lead) {
            lead
        } else {
            "plaintext"
        };
        let mut rows = Vec::with_capacity(code.len() + 1);
        if !info.is_empty() && !supported {
            rows.push(Line::from(Span::styled(info.to_string(), dim)));
        }
        let plain = |rows: &mut Vec<Line<'static>>| rows.extend(code.iter().map(|line| Line::from(line.to_string())));
        if !syntax || hljs::resolve_id(language).as_deref() == Some("plaintext") {
            plain(&mut rows);
            return rows;
        }
        if self.left <= 0.0 {
            if !self.stopped && self.colour {
                rows.push(Line::from(Span::styled(STOPS_HERE, dim)));
            }
            self.stopped = true;
            plain(&mut rows);
            return rows;
        }
        let text = code.join("\n");
        match highlighted(&text, language, light, &mut self.left, keep) {
            Some(lines) => rows.extend(lines.iter().cloned()),
            None => plain(&mut rows),
        }
        rows
    }
}

struct Cached {
    stamp: u64,
    lines: Option<Rc<Vec<Line<'static>>>>,
    work: f64,
}

thread_local! {
    static BLOCKS: RefCell<(u64, HashMap<(String, bool, String), Cached>)> = RefCell::new((0, HashMap::new()));
}

fn highlighted(code: &str, language: &str, light: bool, left: &mut f64, keep: bool) -> Option<Rc<Vec<Line<'static>>>> {
    let key = (language.to_string(), light, code.to_string());
    BLOCKS.with(|blocks| {
        let (stamp, map) = &mut *blocks.borrow_mut();
        *stamp += 1;
        if let Some(hit) = map.get_mut(&key) {
            hit.stamp = *stamp;
            *left -= hit.work;
            return hit.lines.clone();
        }
        let before = *left;
        let lines = hljs::highlight_block(code, language, left).map(|tree| Rc::new(rows(&chalk_tree(&tree, light))));
        if !keep {
            return lines;
        }
        if map.len() >= CACHED_BLOCKS {
            if let Some(oldest) = map.iter().min_by_key(|(_, cached)| cached.stamp).map(|(key, _)| key.clone()) {
                map.remove(&oldest);
            }
        }
        map.insert(key, Cached { stamp: *stamp, lines: lines.clone(), work: before - *left });
        lines
    })
}

type Chain = &'static [(u8, u8)];

const BLUE_BRIGHT: Chain = &[(94, 39)];
const BLUE: Chain = &[(34, 39)];
const CYAN: Chain = &[(36, 39)];
const CYAN_DIM: Chain = &[(36, 39), (2, 22)];
const GREEN: Chain = &[(32, 39)];
const RED: Chain = &[(31, 39)];
const YELLOW: Chain = &[(33, 39)];
const GREY: Chain = &[(90, 39)];
const ITALIC: Chain = &[(3, 23)];
const BOLD: Chain = &[(1, 22)];
const UNDERLINE: Chain = &[(4, 24)];
const RESET: Chain = &[(0, 0)];

fn table(scope: &str, light: bool) -> Option<Chain> {
    Some(match scope {
        "keyword" | "literal" | "class" | "title.class" | "name" => {
            if light {
                BLUE
            } else {
                BLUE_BRIGHT
            }
        }
        "built_in" | "attr" => CYAN,
        "type" => CYAN_DIM,
        "number" | "comment" | "doctag" | "addition" => GREEN,
        "regexp" | "string" | "deletion" => RED,
        "function" | "title.function" => YELLOW,
        "meta" | "tag" => GREY,
        "emphasis" => ITALIC,
        "strong" => BOLD,
        "link" => UNDERLINE,
        "subst" | "symbol" | "title" | "params" | "meta-keyword" | "meta-string" | "meta.keyword" | "meta.string" | "section"
        | "attribute" | "variable" | "bullet" | "code" | "quote" => RESET,
        _ => return None,
    })
}

fn style_of(scope: &str, light: bool) -> Option<Chain> {
    let mut scope = scope.strip_prefix("hljs-").unwrap_or(scope);
    loop {
        if let Some(chain) = table(scope, light) {
            return Some(chain);
        }
        scope = &scope[..scope.rfind('.')?];
    }
}

fn sgr(code: u8) -> String {
    format!("\x1b[{code}m")
}

fn chalk(chain: Chain, text: String) -> String {
    if text.is_empty() {
        return text;
    }
    let open: String = chain.iter().map(|(open, _)| sgr(*open)).collect();
    let close: String = chain.iter().rev().map(|(_, close)| sgr(*close)).collect();
    let mut text = text;
    if text.contains('\x1b') {
        for (opening, closing) in chain.iter().rev() {
            text = text.replace(&sgr(*closing), &sgr(*opening));
        }
    }
    if text.contains('\n') {
        let mut encased = String::with_capacity(text.len() + 16);
        for (at, line) in text.split('\n').enumerate() {
            if at > 0 {
                let carriage = encased.ends_with('\r');
                if carriage {
                    encased.pop();
                }
                encased.push_str(&close);
                encased.push_str(if carriage { "\r\n" } else { "\n" });
                encased.push_str(&open);
            }
            encased.push_str(line);
        }
        text = encased;
    }
    format!("{open}{text}{close}")
}

fn chalk_tree(blocks: &[Block], light: bool) -> String {
    fn node(block: &Block, light: bool) -> String {
        match block {
            Block::Text(text) => text.clone(),
            Block::Scope(scope, children) => {
                let inner: String = children.iter().map(|child| node(child, light)).collect();
                match scope.as_deref().and_then(|scope| style_of(scope, light)) {
                    Some(chain) => chalk(chain, inner),
                    None => inner,
                }
            }
        }
    }
    blocks.iter().map(|block| node(block, light)).collect()
}

#[derive(Clone, Copy, Default, PartialEq)]
struct Pen {
    fg: Option<u8>,
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
}

impl Pen {
    fn apply(&mut self, code: u8) {
        match code {
            0 => *self = Pen::default(),
            1 => self.bold = true,
            2 => self.dim = true,
            22 => (self.bold, self.dim) = (false, false),
            3 => self.italic = true,
            23 => self.italic = false,
            4 => self.underline = true,
            24 => self.underline = false,
            30..=37 => self.fg = Some(code - 30),
            90..=97 => self.fg = Some(code - 90 + 8),
            39 => self.fg = None,
            _ => {}
        }
    }

    fn style(self) -> Style {
        let mut style = Style::default();
        if let Some(fg) = self.fg {
            style = style.fg(Color::Indexed(fg));
        }
        for (on, modifier) in [(self.bold, Modifier::BOLD), (self.dim, Modifier::DIM), (self.italic, Modifier::ITALIC), (self.underline, Modifier::UNDERLINED)] {
            if on {
                style = style.add_modifier(modifier);
            }
        }
        style
    }
}

fn rows(ansi: &str) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut pen = Pen::default();
    let mut rest = ansi;
    let push = |spans: &mut Vec<Span<'static>>, text: &str, style: Style| {
        if text.is_empty() {
            return;
        }
        match spans.last_mut() {
            Some(last) if last.style == style => last.content.to_mut().push_str(text),
            _ => spans.push(Span::styled(text.to_string(), style)),
        }
    };
    while !rest.is_empty() {
        let stop = rest.find(['\x1b', '\n']).unwrap_or(rest.len());
        push(&mut spans, rest[..stop].strip_suffix('\r').unwrap_or(&rest[..stop]), pen.style());
        rest = &rest[stop..];
        if let Some(after) = rest.strip_prefix('\n') {
            lines.push(Line::from(std::mem::take(&mut spans)));
            rest = after;
        } else if let Some(after) = rest.strip_prefix("\x1b[") {
            let end = after.find('m').unwrap_or(after.len());
            pen.apply(after[..end].parse().unwrap_or(0));
            rest = after.get(end + 1..).unwrap_or("");
        }
    }
    lines.push(Line::from(spans));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fences_colour_as_the_reference_fence_highlighter_does() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!("fence_reference.json")).expect("fixture");
        let mut differing = Vec::new();
        for case in fixture.as_array().expect("cases") {
            let language = case["language"].as_str().unwrap_or_default();
            let code = case["code"].as_str().unwrap_or_default();
            let light = case["light"].as_bool().unwrap_or(false);
            let expected = rows(case["ansi"].as_str().unwrap_or_default());
            let mut work = f64::INFINITY;
            let got = hljs::highlight_block(code, language, &mut work).map(|tree| rows(&chalk_tree(&tree, light)));
            let got = got.unwrap_or_else(|| rows(code));
            if got != expected {
                differing.push(format!("{language} light={light}: {code:?}\n  got      {got:?}\n  expected {expected:?}"));
            }
        }
        assert!(differing.is_empty(), "{} differing:\n{}", differing.len(), differing.join("\n"));
    }

    #[test]
    fn a_reset_scope_ends_the_enclosing_colour_for_the_rest_of_it() {
        let mut work = f64::INFINITY;
        let tree = hljs::highlight_block("`a ${x} b`", "javascript", &mut work).expect("read");
        let line = rows(&chalk_tree(&tree, false)).remove(0);
        let fg = |text: &str| line.spans.iter().find(|span| span.content.contains(text)).map(|span| span.style.fg);
        assert_eq!(fg("`a "), Some(Some(Color::Indexed(1))));
        assert_eq!(fg(" b`"), Some(None), "{line:?}");
    }

    #[test]
    fn the_label_names_a_language_no_grammar_reads_and_its_lead_still_colours() {
        let mut fences = Fences::new(true);
        let rows = fences.rows("rust,ignore", &["fn main() {}"], true, false);
        assert_eq!(rows[0].spans[0].content, "rust,ignore");
        assert!(rows[0].spans[0].style.add_modifier.contains(Modifier::DIM));
        let keyword = rows[1].spans.iter().find(|span| span.content == "fn").expect("fn");
        assert_eq!(keyword.style.fg, Some(Color::Indexed(12)), "blueBright on a dark theme");
        let light = Fences::new(true).rows("rust", &["fn main() {}"], true, true);
        assert_eq!(light.len(), 1, "a language a grammar reads has no label");
        assert_eq!(light[0].spans.iter().find(|span| span.content == "fn").expect("fn").style.fg, Some(Color::Indexed(4)), "blue on a light theme");
        let off = Fences::new(true).rows("rust", &["fn main() {}"], false, false);
        assert_eq!(off[0].spans[0].content, "rust", "with highlighting off every language is labelled");
        assert!(off[1].spans.iter().all(|span| span.style == Style::default()));
        let text = Fences::new(true).rows("text", &["fn main() {}"], true, false);
        assert_eq!(text.len(), 1);
        assert_eq!(text[0].spans[0].style, Style::default(), "plaintext draws as it is");
    }

    #[test]
    fn code_past_the_messages_allowance_draws_plain_under_one_notice() {
        let line = "x = \"".to_string() + &"y".repeat(194) + "\"";
        let block: Vec<&str> = std::iter::repeat(line.as_str()).take(200).collect();
        let mut fences = Fences::new(true);
        let mut first_plain = None;
        let mut notices = 0;
        for at in 0..24 {
            let rows = fences.rows("python", &block, true, false);
            notices += rows.iter().filter(|row| row.spans.first().is_some_and(|span| span.content == STOPS_HERE)).count();
            let coloured = rows.iter().any(|row| row.spans.iter().any(|span| span.style.fg.is_some()));
            match first_plain {
                None if !coloured => first_plain = Some(at),
                Some(_) => assert!(!coloured, "block {at} after the allowance ran out"),
                None => {}
            }
        }
        assert_eq!(first_plain, Some(15), "left {}", fences.left);
        assert_eq!(notices, 1, "the notice shows once a message");
        let mut quiet = Fences::new(false);
        quiet.left = 0.0;
        assert_eq!(quiet.rows("python", &block, true, false).len(), block.len(), "no notice without colour");
    }
}
