use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::Instant;

use ratatui::style::Modifier;
use ratatui::text::Span;
use serde_json::Value;

use super::App;
use crate::api::{ContentBlock, Message};

const SHOWN: usize = 5;
const KEPT_MATCHES: usize = SHOWN * 4;
const MATCH_CEILING: usize = KEPT_MATCHES * 10;
const LABEL_WIDTH: usize = 28;
const URL_LIMIT: usize = 2048;
const BLOCK_TAIL: usize = 8192;
const SCAN_LIMIT: usize = 65536;
const SCAN_MESSAGES: usize = 256;
const SLOW_MS: u128 = 50;
const SCHEMES: [&str; 13] =
    ["https", "http", "vscode", "vscode-insiders", "cursor", "windsurf", "zed", "jetbrains", "idea", "slack", "linear", "notion", "figma"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FooterLink {
    pub(super) url: String,
    pub(super) label: String,
}

struct Keyed<'a> {
    raw: &'a str,
}

impl Keyed<'_> {
    fn same(&self, link: &FooterLink) -> bool {
        link.url == self.raw
            || link.url == super::pr_status::templated(self.raw, crate::config::setting_by_source("prUrlTemplate").last().and_then(|(_, value)| value.as_str()))
    }
}

#[derive(Default)]
struct Cache {
    regexes: HashMap<String, Option<regress::Regex>>,
    pins: HashMap<String, Option<String>>,
    unreadable: HashSet<String>,
    placeholders: HashSet<String>,
}

static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Mutex::default);

fn warn(message: &str) {
    crate::skills::debug_log_at("WARN", message);
}

impl Cache {
    fn regex(&mut self, pattern: &str) -> Option<regress::Regex> {
        self.regexes
            .entry(pattern.to_string())
            .or_insert_with(|| {
                regress::Regex::new(pattern)
                    .map_err(|error| warn(&format!("[footerLinks] invalid pattern {pattern}: {error}")))
                    .ok()
            })
            .clone()
    }

    fn pin(&mut self, template: &str) -> Option<String> {
        self.pins
            .entry(template.to_string())
            .or_insert_with(|| {
                let pinned = reqwest::Url::parse(&fill(template, |_| "x".to_string())).ok().filter(|url| SCHEMES.contains(&url.scheme())).map(|url| origin(&url));
                if pinned.is_none() {
                    warn(&format!(
                        "[footerLinks] url template \"{template}\" must have a literal origin with an allowlisted scheme (e.g. https://host/...); skipping"
                    ));
                }
                pinned
            })
            .clone()
    }

    fn unreadable(&mut self, shape: String) {
        if self.unreadable.insert(shape.clone()) {
            warn(&format!(
                "[footerLinks] skipping a 'regex' entry with non-string fields (pattern/url/label types: {shape}); the entry is preserved in settings"
            ));
        }
    }

    fn placeholders(&mut self, pattern: &str, url: &str, label: Option<&str>) {
        if !self.placeholders.insert(format!("{pattern}\0{url}\0{}", label.unwrap_or(""))) {
            return;
        }
        static GROUP: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\(\?<([^>=!][^>]*)>").expect("group pattern"));
        let groups: HashSet<&str> = GROUP.captures_iter(pattern).filter_map(|group| group.get(1)).map(|name| name.as_str()).collect();
        for text in [url, label.unwrap_or("")] {
            for name in PLACEHOLDER.captures_iter(text).filter_map(|found| found.get(1)) {
                if !groups.contains(name.as_str()) {
                    warn(&format!("[footerLinks] template references {{{}}} but pattern {pattern} has no such named capture group", name.as_str()));
                }
            }
        }
    }
}

static PLACEHOLDER: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\{([^{}]+)\}").expect("placeholder pattern"));

fn fill(template: &str, value: impl Fn(&str) -> String) -> String {
    PLACEHOLDER.replace_all(template, |found: &regex::Captures| value(&found[1])).into_owned()
}

fn origin(url: &reqwest::Url) -> String {
    let tuple = url.origin();
    if tuple.is_tuple() {
        return tuple.ascii_serialization();
    }
    let host = url.host_str().unwrap_or("");
    match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    }
}

fn link_url(template: &str, groups: &HashMap<&str, &str>) -> Option<String> {
    static DOTS: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)^(?:\.|%2e){1,2}$").expect("dot segment pattern"));
    let url = fill(template, |name| crate::claudeai_plugins::uri_component(groups.get(name).copied().unwrap_or("")));
    let path = url.find(['?', '#']).map_or(url.as_str(), |at| &url[..at]);
    (!path.split(['/', '\\']).any(|segment| DOTS.is_match(segment))).then_some(url)
}

fn label_text(text: &str) -> String {
    let plain: String = crate::policy_helpers::strip_ansi(text).chars().filter(|ch| !matches!(ch, '\0'..='\x1f' | '\x7f')).collect();
    let plain = plain.trim();
    if bun_width::width(plain) <= LABEL_WIDTH {
        return plain.to_string();
    }
    let mut out = String::new();
    let mut width = 0;
    for grapheme in bun_width::graphemes::graphemes(plain) {
        let cost = bun_width::width(grapheme);
        if width + cost > LABEL_WIDTH - 1 {
            break;
        }
        out.push_str(grapheme);
        width += cost;
    }
    out.push('\u{2026}');
    out
}

fn configured() -> Vec<Value> {
    let sources = crate::config::setting_by_source("footerLinksRegexes");
    ["policySettings", "flagSettings", "userSettings"]
        .iter()
        .flat_map(|name| sources.iter().filter(move |(source, _)| source == name))
        .filter_map(|(_, value)| value.as_array())
        .flatten()
        .cloned()
        .collect()
}

fn scan(entries: &[Value], text: &str) -> Vec<FooterLink> {
    if entries.is_empty() || text.is_empty() {
        return Vec::new();
    }
    let units: Vec<u16> = text.encode_utf16().collect();
    let mut cache = CACHE.lock().unwrap_or_else(|error| error.into_inner());
    let mut found: Vec<(usize, FooterLink)> = Vec::new();
    for entry in entries {
        if entry.get("type").and_then(Value::as_str) != Some("regex") {
            continue;
        }
        let kind = |key: &str| match entry.get(key) {
            None => "undefined",
            Some(Value::String(_)) => "string",
            Some(Value::Number(_)) => "number",
            Some(Value::Bool(_)) => "boolean",
            Some(_) => "object",
        };
        let (Some(pattern), Some(template)) = (entry.get("pattern").and_then(Value::as_str), entry.get("url").and_then(Value::as_str)) else {
            cache.unreadable(format!("{}/{}/{}", kind("pattern"), kind("url"), kind("label")));
            continue;
        };
        let label = match entry.get("label") {
            None => None,
            Some(Value::String(label)) => Some(label.as_str()),
            Some(_) => {
                cache.unreadable(format!("{}/{}/{}", kind("pattern"), kind("url"), kind("label")));
                continue;
            }
        };
        let Some(regex) = cache.regex(pattern) else { continue };
        let Some(pin) = cache.pin(template) else { continue };
        cache.placeholders(pattern, template, label);
        let started = Instant::now();
        let mut kept: Vec<regress::Match> = Vec::new();
        let mut count = 0;
        for captures in regex.find_from_ucs2(&units, 0) {
            count += 1;
            if count > MATCH_CEILING {
                warn(&format!(
                    "[footerLinks] pattern {pattern} exceeded {MATCH_CEILING} matches in one scan; stopping (newest matches beyond the ceiling are not collected)"
                ));
                break;
            }
            kept.push(captures);
            if kept.len() > KEPT_MATCHES {
                kept.remove(0);
            }
        }
        let (mut long_warned, mut url_warned, mut empty_warned) = (false, false, false);
        for captures in &kept {
            let whole = String::from_utf16_lossy(&units[captures.range()]);
            let values: Vec<(&str, String)> =
                captures.named_groups().map(|(name, range)| (name, range.map_or_else(String::new, |range| String::from_utf16_lossy(&units[range])))).collect();
            let groups: HashMap<&str, &str> = values.iter().map(|(name, value)| (*name, value.as_str())).collect();
            let url = link_url(template, &groups);
            if let Some(url) = url.as_ref().filter(|url| url.encode_utf16().count() > URL_LIMIT) {
                if !long_warned {
                    long_warned = true;
                    warn(&format!("[footerLinks] dropping over-length url ({} > {URL_LIMIT} chars) for pattern {pattern}", url.encode_utf16().count()));
                }
                continue;
            }
            let parsed = url.as_deref().and_then(|url| reqwest::Url::parse(url).ok());
            let Some(url) = url.filter(|_| parsed.as_ref().is_some_and(|parsed| origin(parsed) == pin)) else {
                if !url_warned {
                    url_warned = true;
                    let why = if parsed.is_some() { "origin-shifted" } else if link_url(template, &groups).is_none() { "dot-segment" } else { "unparseable" };
                    warn(&format!("[footerLinks] dropping {why} url for pattern {pattern}"));
                }
                continue;
            };
            let label = label_text(&match label {
                Some(label) => fill(label, |name| groups.get(name).copied().unwrap_or("").to_string()),
                None => whole,
            });
            if label.is_empty() {
                if !empty_warned {
                    empty_warned = true;
                    warn(&format!("[footerLinks] dropping match with empty label for pattern {pattern}"));
                }
                continue;
            }
            found.push((captures.start(), FooterLink { url, label }));
        }
        let spent = started.elapsed().as_millis();
        if spent > SLOW_MS {
            warn(&format!("[footerLinks] slow pattern ({spent}ms): {pattern}"));
        }
    }
    found.sort_by_key(|(index, _)| *index);
    found.into_iter().map(|(_, link)| link).collect()
}

fn merge(links: &[FooterLink], newest_first: Vec<FooterLink>, keyed: Option<&Keyed>) -> Option<Vec<FooterLink>> {
    let mut fresh: Vec<FooterLink> = Vec::new();
    for link in newest_first {
        if fresh.iter().any(|kept| kept.url == link.url) || keyed.is_some_and(|keyed| keyed.same(&link)) {
            continue;
        }
        fresh.push(link);
    }
    if fresh.is_empty() {
        return None;
    }
    let older: Vec<FooterLink> = links.iter().filter(|link| !fresh.iter().any(|kept| kept.url == link.url)).cloned().collect();
    let next: Vec<FooterLink> = fresh.into_iter().chain(older).take(SHOWN).collect();
    (next != links).then_some(next)
}

fn block_tail(text: &str) -> &str {
    tail_units(text, BLOCK_TAIL)
}

fn tail_units(text: &str, units: usize) -> &str {
    let mut count = 0;
    for (at, ch) in text.char_indices().rev() {
        count += ch.len_utf16();
        if count > units {
            return &text[at + ch.len_utf8()..];
        }
    }
    text
}

fn carries_results(message: &Message) -> bool {
    message.content.iter().any(|block| matches!(block, ContentBlock::ToolResult { .. }))
}

fn since_last_prompt(messages: &[Message]) -> &[Message] {
    const INTERRUPTED: [&str; 2] = ["[Request interrupted by user]", "[Request interrupted by user for tool use]"];
    const MID_TURN: [&str; 3] = [
        "The user sent a new message while you were working:\n",
        "A message arrived in the bound thread while you were working:\n",
        "Messages arrived in the bound thread while you were working:\n",
    ];
    let prompt = messages.iter().rposition(|message| {
        if message.role != "user" || carries_results(message) {
            return false;
        }
        let first = match message.content.first() {
            Some(ContentBlock::Text { text, .. }) => text.as_str(),
            _ => "",
        };
        let unwrapped = first.strip_prefix("<system-reminder>\n").unwrap_or(first);
        !INTERRUPTED.contains(&first) && !MID_TURN.iter().any(|marker| unwrapped.starts_with(marker))
    });
    prompt.map_or(messages, |at| &messages[at + 1..])
}

fn result_text(content: &Value) -> Option<String> {
    match content {
        Value::String(text) => Some(text.clone()),
        Value::Array(blocks) => {
            let texts: Vec<&str> = blocks
                .iter()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect();
            (!texts.is_empty()).then(|| texts.join("\n"))
        }
        _ => None,
    }
}

fn scanned_text(messages: &[Message]) -> String {
    let mut parts: Vec<String> = Vec::new();
    let (mut units, mut counted) = (0, 0);
    for message in messages.iter().rev() {
        if units >= SCAN_LIMIT || counted >= SCAN_MESSAGES {
            break;
        }
        let texts: Vec<String> = match message.role.as_str() {
            "assistant" => message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text, .. } => Some(block_tail(text).to_string()),
                    _ => None,
                })
                .collect(),
            "user" => message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::ToolResult { content, .. } => result_text(content).map(|text| block_tail(&text).to_string()),
                    _ => None,
                })
                .collect(),
            _ => continue,
        };
        let eligible = match message.role.as_str() {
            "assistant" => message.content.iter().any(|block| matches!(block, ContentBlock::Text { .. })),
            _ => message.content.iter().any(|block| matches!(block, ContentBlock::ToolResult { content, .. } if result_text(content).is_some())),
        };
        if !eligible {
            continue;
        }
        counted += 1;
        let texts: Vec<String> = texts.into_iter().filter(|text| !text.is_empty()).collect();
        if texts.is_empty() {
            continue;
        }
        let joined = texts.join("\n");
        units += joined.encode_utf16().count() + usize::from(!parts.is_empty());
        parts.push(joined);
    }
    parts.reverse();
    let text = parts.join("\n");
    tail_units(&text, SCAN_LIMIT).to_string()
}

impl App {
    fn keyed_link(&self) -> Option<Keyed<'_>> {
        self.pr_status.current.as_ref().map(|pr| Keyed { raw: pr.url() })
    }

    pub(super) fn scan_footer_links(&mut self) {
        self.scan_footer_links_with(&configured());
    }

    fn scan_footer_links_with(&mut self, entries: &[Value]) {
        if entries.is_empty() {
            return;
        }
        let mut found = scan(entries, &scanned_text(since_last_prompt(&self.messages)));
        if found.is_empty() {
            return;
        }
        found.reverse();
        if let Some(next) = merge(&self.footer_links, found, self.keyed_link().as_ref()) {
            self.footer_links = next;
            super::frame_clock::changed();
        }
    }

    pub(super) fn restore_footer_links(&mut self) {
        let entries = configured();
        let mut found = scan(&entries, &scanned_text(&self.messages));
        found.reverse();
        self.footer_links = merge(&[], found, self.keyed_link().as_ref()).unwrap_or_default();
    }

    fn shown_footer_links(&self) -> impl Iterator<Item = &FooterLink> {
        let keyed = self.keyed_link();
        let room = SHOWN - usize::from(keyed.is_some());
        self.footer_links.iter().filter(move |link| keyed.as_ref().is_none_or(|keyed| !keyed.same(link))).take(room)
    }

    pub(super) fn footer_links_text(&self) -> Option<String> {
        let mut text = self.pr_footer_text();
        for link in self.shown_footer_links() {
            let text = text.get_or_insert_with(String::new);
            if !text.is_empty() {
                text.push_str(" \u{b7} ");
            }
            text.push_str(&link.label);
        }
        text
    }

    pub(super) fn style_footer_links(&self, spans: &mut Vec<Span<'static>>) {
        let links: Vec<&FooterLink> = self.shown_footer_links().collect();
        if links.is_empty() {
            return;
        }
        let tail = links.iter().map(|link| link.label.as_str()).collect::<Vec<_>>().join(" \u{b7} ");
        let Some((index, at)) = spans.iter().enumerate().find_map(|(index, span)| {
            let content = span.content.as_ref();
            content
                .match_indices(&tail)
                .map(|(at, _)| at)
                .find(|at| {
                    let after = &content[at + tail.len()..];
                    (*at == 0 || content[..*at].ends_with(' ')) && (after.is_empty() || after.starts_with(' '))
                })
                .map(|at| (index, at))
        }) else {
            return;
        };
        let content = spans[index].content.to_string();
        let style = spans[index].style;
        let dim = self.theme.dim_style();
        let linked = super::pr_status::link_supported();
        let mut replacement = Vec::new();
        if at > 0 {
            replacement.push(Span::styled(content[..at].to_string(), style));
        }
        for (position, link) in links.iter().enumerate() {
            if position > 0 {
                replacement.push(Span::styled(" \u{b7} ", dim));
            }
            let mut label = dim;
            if linked {
                label = label.add_modifier(Modifier::UNDERLINED);
                if let Some(id) = crate::ansi::register_link(&link.url) {
                    label = label.patch(crate::ansi::link_style(id));
                }
            }
            replacement.push(Span::styled(link.label.clone(), label));
        }
        let end = at + tail.len();
        if end < content.len() {
            replacement.push(Span::styled(content[end..].to_string(), style));
        }
        spans.splice(index..=index, replacement);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use serde_json::json;

    fn assistant(text: &str) -> Message {
        let mut message = Message::system(text);
        message.role = "assistant".into();
        message
    }

    fn user(blocks: Vec<ContentBlock>) -> Message {
        let mut message = Message::system("");
        message.role = "user".into();
        message.content = blocks;
        message
    }

    fn ticket() -> Value {
        json!({"type": "regex", "pattern": "(?<id>TKT-\\d+)", "url": "https://tickets.example.com/browse/{id}"})
    }

    #[test]
    fn a_match_builds_its_link_and_a_bad_template_builds_none() {
        let entries = [
            ticket(),
            json!({"type": "regex", "pattern": "PR (?<n>\\d+)", "url": "https://git.example.com/pr/{n}", "label": "Review {n}"}),
            json!({"type": "regex", "pattern": "x", "url": "ftp://files.example.com/{x}"}),
            json!({"type": "regex", "pattern": "(?<p>\\.\\.)", "url": "https://dots.example.com/{p}/a"}),
            json!({"type": "regex", "pattern": "(?<h>evil\\.com)", "url": "https://{h}/a"}),
            json!({"type": "other", "pattern": "TKT", "url": "https://other.example.com"}),
            json!({"type": "regex", "pattern": 5, "url": "https://n.example.com"}),
        ];
        let found = scan(&entries, "see TKT-12 then PR 7 at .. and evil.com and TKT-9");
        assert_eq!(
            found,
            [
                FooterLink { url: "https://tickets.example.com/browse/TKT-12".into(), label: "TKT-12".into() },
                FooterLink { url: "https://git.example.com/pr/7".into(), label: "Review 7".into() },
                FooterLink { url: "https://tickets.example.com/browse/TKT-9".into(), label: "TKT-9".into() },
            ]
        );
        assert_eq!(label_text("\u{1b}[1mABCDEFGHIJKLMNOPQRSTUVWXYZ0123\u{1b}[0m"), "ABCDEFGHIJKLMNOPQRSTUVWXYZ0\u{2026}");
    }

    #[test]
    fn digit_and_word_classes_read_ascii_only() {
        let entries = [ticket(), json!({"type": "regex", "pattern": "@(?<u>\\w+)", "url": "https://people.example.com/{u}"})];
        let found = scan(&entries, "TKT-\u{663}\u{664} TKT-\u{ff15} TKT-7\u{668} @jos\u{e9}");
        assert_eq!(
            found,
            [
                FooterLink { url: "https://tickets.example.com/browse/TKT-7".into(), label: "TKT-7".into() },
                FooterLink { url: "https://people.example.com/jos".into(), label: "@jos".into() },
            ]
        );
    }

    #[test]
    fn newer_badges_lead_and_the_oldest_fall_off() {
        let link = |n: u32| FooterLink { url: format!("https://t.example.com/{n}"), label: format!("T{n}") };
        let old: Vec<FooterLink> = (1..=4).map(link).collect();
        let next = merge(&old, vec![link(6), link(5), link(6), link(2)], None).expect("changed");
        let labels: Vec<&str> = next.iter().map(|link| link.label.as_str()).collect();
        assert_eq!(labels, ["T6", "T5", "T2", "T1", "T3"]);
        assert_eq!(merge(&next, Vec::new(), None), None);
    }

    #[tokio::test]
    async fn a_turns_matches_draw_as_linked_badges_in_the_footer() {
        let cwd = crate::platform::canonicalize(&std::env::temp_dir()).unwrap().join(format!("footer-links-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let (mut app, _events) = App::for_test(&cwd);
        app.messages = vec![
            user(vec![ContentBlock::text("earlier")]),
            assistant("filed TKT-1"),
            user(vec![ContentBlock::text("open a ticket")]),
            user(vec![ContentBlock::tool_result("t1", json!([{"type": "text", "text": "created TKT-2"}]), false)]),
            assistant("Done: TKT-3"),
        ];
        app.scan_footer_links_with(&[ticket()]);
        let labels: Vec<&str> = app.footer_links.iter().map(|link| link.label.as_str()).collect();
        assert_eq!(labels, ["TKT-3", "TKT-2"]);
        let mut terminal = Terminal::new(TestBackend::new(120, 6)).expect("a test terminal");
        terminal.draw(|f| app.draw_status(f, f.area())).expect("a frame");
        let buffer = terminal.backend().buffer();
        let rows: Vec<String> = (0..buffer.area.height)
            .map(|y| (0..buffer.area.width).map(|x| buffer[(x, y)].symbol()).collect::<String>())
            .collect();
        let (y, row) = rows.iter().enumerate().find(|(_, row)| row.contains("TKT-3 \u{b7} TKT-2")).expect("the badges are in the footer");
        let x = (0..buffer.area.width - 5)
            .find(|&x| (0..5u16).all(|i| buffer[(x + i, y as u16)].symbol() == &"TKT-3"[usize::from(i)..usize::from(i) + 1]))
            .expect("the first badge's cells");
        let cell = &buffer[(x, y as u16)];
        assert_eq!(cell.modifier.contains(Modifier::UNDERLINED), super::super::pr_status::link_supported(), "{row}");
        assert_eq!(cell.fg, app.theme.dim_style().fg.unwrap_or_default());
        assert!(!row.contains("TKT-1"), "{row}");
        let _ = std::fs::remove_dir_all(&cwd);
        std::mem::forget(app);
    }
}
