use std::sync::LazyLock;

use regex::Regex;

pub(super) const DEFAULT: &str = "You should know";
const HEADS_UP: &str = "Heads up";
const OPENER: &str = "Here is a note offered by a side agent:";

#[derive(Debug, PartialEq)]
pub(super) struct Note {
    pub tag: &'static str,
    pub line: String,
    pub explanation: Option<String>,
}

fn clean(text: &str) -> String {
    static CONTROL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\p{Cc}\p{Cf}\x{2028}\x{2029}]").unwrap());
    CONTROL.replace_all(&crate::policy_helpers::strip_ansi(text), "").into_owned()
}

fn plain(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn unquote(text: &str) -> &str {
    let text = text.trim().trim_end_matches('.');
    for (left, right) in [('"','"'), ('\'', '\''), ('“','”'), ('‘','’'), ('`','`')] {
        if let Some(inner) = text.strip_prefix(left).and_then(|s| s.strip_suffix(right)).filter(|s| !s.contains(right)) {
            return inner.trim().trim_end_matches('.');
        }
    }
    text
}

pub(super) fn parse(answer: &str) -> Result<Option<Note>, ()> {
    static LEARN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^learn\s*:\s*").unwrap());
    static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?i)^[\s>*_"'“”‘’`]*tag[\s*_"'“”‘’`]*(?::\s*|[-–—](?:\s+|$))"#).unwrap());
    static HEADS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^\W*heads[\s-]*up\W*$").unwrap());
    static INLINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)[.\s—–-]*\s\**tag\**\s*:\s*\**\s*(heads[\s-]*up|you should know)\W*$").unwrap());
    static NONE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^none\s*(?:[.!?()\[\]:;,-]|$)").unwrap());
    static END: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"[.!?…]["'”’`)\]]*$"#).unwrap());
    let mut lines = Vec::new();
    let mut explanation = None;
    let mut learned = false;
    let mut source = answer.split('\n');
    while let Some(raw) = source.next() {
        let cleaned = clean(raw);
        if learned && cleaned.trim_start().get(..8).is_some_and(|s| s.eq_ignore_ascii_case("explain:")) {
            let mut body = cleaned.trim_start()[8..].to_owned();
            for line in source {
                body.push('\n');
                body.push_str(line);
            }
            explanation = (!body.trim().is_empty()).then(|| body.trim().to_owned());
            break;
        }
        let line = plain(&cleaned);
        let line = line.strip_prefix(['-', '*', '•']).and_then(|s| s.strip_prefix(' ')).map(str::to_owned).unwrap_or(line);
        learned |= LEARN.is_match(&line);
        lines.push(line);
    }
    let tag = lines.iter().find_map(|s| TAG.find(s).map(|m| &s[m.end()..]));
    for (index, line) in lines.iter().enumerate() {
        let Some(prefix) = LEARN.find(line) else { continue };
        let mut topic = line[prefix.end()..].trim().to_owned();
        let first = INLINE.replace(unquote(&topic), "");
        let first = unquote(&first);
        if first.is_empty() || NONE.is_match(first) {
            return Ok(None);
        }
        for next in &lines[index + 1..] {
            if next.is_empty() || LEARN.is_match(next) || TAG.is_match(next) || topic.trim_end_matches(['"', '\'', '”', '’', '`']).ends_with('?') {
                break;
            }
            topic.push(' ');
            topic.push_str(next);
        }
        let topic = unquote(&topic);
        let inline = INLINE.captures(topic);
        let tag = tag.or_else(|| inline.as_ref()?.get(1).map(|m| m.as_str()));
        let tag = if tag.is_some_and(|s| HEADS.is_match(s)) { HEADS_UP } else { DEFAULT };
        let mut line = inline.map_or(topic, |m| unquote(&topic[..m.get(0).unwrap().start()])).to_owned();
        if !END.is_match(&line) {
            line.push('.');
        }
        if line.encode_utf16().count() <= 240 {
            return Ok(Some(Note { tag, line, explanation }));
        }
    }
    Err(())
}

fn clipped(s: &str, max: usize) -> &str {
    let mut count = 0;
    for (i, c) in s.char_indices() {
        count += c.len_utf16();
        if count > max { return &s[..i] }
    }
    s
}

#[derive(Default)]
pub(super) struct Card {
    pub title: String,
    pub lead: String,
    pub sketch: Vec<String>,
    pub caption: String,
}

impl Card {
    fn finish(&mut self, cards: &mut Vec<Card>) {
        if self.title.is_empty() && self.lead.is_empty() && self.sketch.is_empty() && self.caption.is_empty() { return }
        for text in [&mut self.lead, &mut self.caption] {
            if text.encode_utf16().count() > 4000 {
                let short = clipped(text, 3999);
                let cut = short.rfind(char::is_whitespace).filter(|&at| short[..at].encode_utf16().count() > 2000).unwrap_or(short.len());
                text.truncate(cut);
                text.push('…');
            }
        }
        cards.push(std::mem::take(self));
    }

    fn quoted(&self) -> String {
        let mut parts = Vec::new();
        if !self.title.is_empty() { parts.push(format!("**{}**", self.title)); }
        if !self.lead.is_empty() { parts.push(self.lead.clone()); }
        if !self.sketch.is_empty() { parts.push(format!("```\n{}\n```", self.sketch.join("\n"))); }
        if !self.caption.is_empty() { parts.push(self.caption.clone()); }
        parts.join("\n")
    }
}

pub(super) fn cards(text: &str) -> Vec<Card> {
    static TITLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:\*\*([^*]+)\*\*|#+\s*(.+))$").unwrap());
    let mut cards = Vec::new();
    let mut card = Card::default();
    let (mut fenced, mut had_fence) = (false, false);
    for raw in text.split('\n') {
        let line = clean(raw);
        let line = line.trim_end();
        if line.trim_start().starts_with("```") {
            if !fenced && had_fence { card.finish(&mut cards); }
            fenced = !fenced;
            had_fence = true;
        } else if fenced {
            if card.sketch.len() < 12 { card.sketch.push(clipped(line, 120).into()); }
        } else if let Some(title) = TITLE.captures(line.trim_start()) {
            card.finish(&mut cards);
            had_fence = false;
            card.title = clipped(&plain(title.get(1).or_else(|| title.get(2)).unwrap().as_str()), 120).into();
        } else if !line.is_empty() {
            let part = if had_fence { &mut card.caption } else { &mut card.lead };
            if !part.is_empty() { part.push('\n'); }
            part.push_str(&plain(line));
        }
        if cards.len() == 4 { return cards }
    }
    card.finish(&mut cards);
    cards
}

pub(super) fn draft(tag: &str, topic: &str, cards: &[Card]) -> String {
    static INVISIBLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\p{Default_Ignorable_Code_Point}\x{1107F}\x{16FE4}]").unwrap());
    static MENTION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(^|[\s。、？！])@(\S)").unwrap());
    static PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[((?:Pasted text|Image|\.\.\.Truncated text|✦ Team setup guide) #\d+(?: \+\d+ lines)?\.*\])").unwrap());
    static ULTRA: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)(ultra)(code|plan|review|think)").unwrap());
    let mut text = format!("{OPENER}\n\n> {tag} · {topic}");
    for card in cards {
        text.push_str("\n>");
        for line in card.quoted().split('\n') {
            text.push_str("\n>");
            if !line.is_empty() { text.push(' '); text.push_str(line); }
        }
    }
    let text = INVISIBLE.replace_all(&text, "");
    let text = MENTION.replace_all(&text, "${1}＠$2");
    let text = PLACEHOLDER.replace_all(&text, "［$1");
    ULTRA.replace_all(&text, "$1-$2").into_owned()
}

pub(super) fn asks_about_notes(text: &str) -> bool {
    static ASK: LazyLock<Regex> = LazyLock::new(|| {
        let name = r"\b(?:head['’]?s[\s‐-―-]*up|you[\s‐-―-]should[\s‐-―-]know)\b";
        let ask = r"\b(?:off|disabl\w*|stop|hide|remove|rid|mute|dismiss|close|no more|go away|what(?:['’]?s| is| are))\b";
        Regex::new(&format!("(?is){name}.{{0,60}}{ask}|{ask}.{{0,60}}{name}")).unwrap()
    });
    if text.contains(OPENER) {
        ASK.is_match(&text.lines().filter(|line| !line.starts_with('>')).collect::<Vec<_>>().join("\n"))
    } else {
        ASK.is_match(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_short_learn_lines_make_notes() {
        assert_eq!(parse("learn: none. tag: Heads up"), Ok(None));
        assert_eq!(parse("a casual warning"), Err(()));
        assert_eq!(parse(&format!("learn: {}", "🙂".repeat(120))), Err(()));
        let note = parse("- Learn: “The cache\nprice doubled.”\n**tag**: Heads-up\nexplain: **Why**\nOne extra read.").unwrap().unwrap();
        assert_eq!((note.tag, note.line.as_str()), (HEADS_UP, "The cache price doubled."));
        assert_eq!(note.explanation.as_deref(), Some("**Why**\nOne extra read."));
        assert_eq!(parse("learn: What changed?\nextra\n").unwrap().unwrap().line, "What changed?");
        assert_eq!(parse("learn: Twice the cost — tag: heads up").unwrap().unwrap().tag, HEADS_UP);
    }

    #[test]
    fn explanation_sketch_and_draft_do_not_activate_prompt_features() {
        let cards = cards("**The costs**\n@private\n```text\n  A -> B\n```\n[Image #1] ultrathink");
        assert_eq!(cards[0].sketch, ["  A -> B"]);
        let text = draft(DEFAULT, "What is expensive?", &cards);
        assert!(text.contains("> ＠private\n> ```\n>   A -> B\n> ```\n> ［Image #1] ultra-think"));
        assert!(!asks_about_notes(&text));
        assert!(asks_about_notes("How do I disable Heads up?"));
    }
}
