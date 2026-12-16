use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::session_title::js_space;

const GATE: &str = "tengu_fancy_truffle";

const PASTED_TEXT_LABEL: &str = "Pasted text:";

pub(crate) const SLASH_AS_TEXT_KEY: &str = "piped-slash-as-text";
pub(crate) const SLASH_AS_TEXT_NOTICE: &str = "Piped text sent as a message, not run as a command";

const MENTIONS_NOTICE: &str = "Didn't apply @ mentions or skill names in a piped prompt \u{b7} type them in your next message";

fn js_trim(text: &str) -> &str {
    text.trim_matches(js_space)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PipedLaunchPrompt {
    pub sent: String,
    pub typed: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PipedText {
    pub text: String,
    pub not_typed: bool,
    pub notice: Option<String>,
}

impl PipedLaunchPrompt {
    pub fn new(typed: &str, sent: &str) -> Option<Self> {
        (js_trim(sent) != js_trim(typed)).then(|| PipedLaunchPrompt { sent: sent.to_string(), typed: typed.to_string() })
    }

    pub fn map(&self, rewrite: impl Fn(&str) -> String) -> Self {
        PipedLaunchPrompt { sent: rewrite(&self.sent), typed: rewrite(&self.typed) }
    }

    fn typed_part(&self, text: &str) -> &str {
        if text == self.sent { &self.typed } else { "" }
    }

    pub fn skips_slash_commands(&self, text: &str) -> bool {
        parse_slash(text).is_some_and(|line| parse_slash(self.typed_part(text)).is_none_or(|typed| typed.command_name != line.command_name))
    }

    pub fn slash_sent_as_text(&self, text: &str) -> bool {
        self.skips_slash_commands(text) && command_name_shape(split_command(js_trim(text)).0)
    }

    pub fn as_description(&self, text: &str) -> PipedText {
        let typed = if text == self.sent || text == js_trim(&self.sent) { self.typed.as_str() } else { "" };
        if typed.starts_with('/') && !slash_not_command(typed) && text.starts_with(typed) {
            let tail = &text[typed.len()..];
            let lead_len = tail.len() - tail.trim_start_matches(js_space).len();
            let lead = if lead_len == 0 { " " } else { &tail[..lead_len] };
            let joined = format!("{typed}{lead}{PASTED_TEXT_LABEL} {}", &tail[lead_len..]);
            let notice = parse_slash(typed).filter(|line| line.args.is_empty()).map(|line| {
                format!("Sent /{} with \"{PASTED_TEXT_LABEL}\" before its arguments \u{b7} type arguments instead of piping", line.command_name)
            });
            return PipedText { text: joined, not_typed: false, notice };
        }
        let labelled = without_reminders(text).trim_start_matches(js_space).starts_with('/');
        let sent = if labelled { format!("{PASTED_TEXT_LABEL}\n{text}") } else { text.to_string() };
        let piped = |notice: Option<&str>| PipedText { text: sent.clone(), not_typed: true, notice: notice.map(str::to_string) };
        if labelled && js_trim(&self.typed).is_empty() && !slash_not_command(without_reminders(text).trim_start_matches(js_space)) {
            return piped(Some(SLASH_AS_TEXT_NOTICE));
        }
        let typed_skill = slash_tokens(&self.typed)
            .into_iter()
            .any(|(start, end)| on_word_edges(&self.typed, start, end) && text.contains(&self.typed[start..end]));
        let mention_source = if js_trim(&self.typed).is_empty() { text } else { self.typed.as_str() };
        let piped_mention = mention_tokens(mention_source).iter().any(|mention| text.contains(mention.as_str()));
        if typed_skill || piped_mention {
            return piped(Some(MENTIONS_NOTICE));
        }
        piped(None)
    }
}

pub fn join_input(typed: &str, piped: &str) -> String {
    match (typed.is_empty(), piped.is_empty()) {
        (true, _) => piped.to_string(),
        (false, true) => typed.to_string(),
        (false, false) => format!("{typed}\n{piped}"),
    }
}

pub fn gate_on() -> bool {
    !(crate::config::growthbook_feature(GATE) == Some(Value::Bool(false)) && !crate::config::growthbook_safe_gate(GATE, true))
}

#[derive(Debug, PartialEq, Eq)]
struct SlashLine {
    command_name: String,
    args: String,
}

fn split_command(line: &str) -> (&str, &str) {
    let rest = line.strip_prefix('/').unwrap_or(line);
    match rest.char_indices().find(|&(_, c)| js_space(c)) {
        None => (rest, ""),
        Some((at, c)) => (&rest[..at], js_trim(&rest[at + c.len_utf8()..])),
    }
}

fn parse_slash(text: &str) -> Option<SlashLine> {
    const MCP: &str = "(MCP)";
    let line = js_trim(text);
    if !line.starts_with('/') {
        return None;
    }
    let (name, args) = split_command(line);
    if name.is_empty() {
        return None;
    }
    if args == MCP {
        return Some(SlashLine { command_name: format!("{name} {MCP}"), args: String::new() });
    }
    if let Some(rest) = args.strip_prefix(MCP).filter(|rest| rest.starts_with(js_space)) {
        return Some(SlashLine { command_name: format!("{name} {MCP}"), args: rest.trim_start_matches(js_space).to_string() });
    }
    Some(SlashLine { command_name: name.to_string(), args: args.to_string() })
}

fn command_name_shape(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '_' | '-'))
}

fn slash_not_command(text: &str) -> bool {
    js_trim(text).starts_with('/') && (!text.starts_with('/') || !command_name_shape(split_command(text).0))
}

fn without_reminders(text: &str) -> &str {
    const OPEN: &str = "<system-reminder>";
    const CLOSE: &str = "</system-reminder>";
    let mut rest = text.trim_start_matches(js_space);
    let mut stripped = false;
    while rest.starts_with(OPEN) {
        let Some(at) = rest.find(CLOSE) else { break };
        rest = rest[at + CLOSE.len()..].trim_start_matches(js_space);
        stripped = true;
    }
    let mut body = (if stripped { rest } else { text }).trim_end_matches(js_space);
    while body.ends_with(CLOSE) {
        let newline = body.rfind('\n');
        if !body[newline.map_or(0, |at| at + 1)..].starts_with(OPEN) {
            break;
        }
        body = newline.map_or("", |at| body[..at].trim_end_matches(js_space));
        stripped = true;
    }
    if !stripped || body.is_empty() { text } else { body }
}

const WORD_LEAD: &str = r"[\t\n\x0B\x0C\r \x{a0}\x{1680}\x{2000}-\x{200a}\x{2028}\x{2029}\x{202f}\x{205f}\x{3000}\x{feff}\x{3002}\x{3001}\x{ff1f}\x{ff01}]";

fn slash_tokens(text: &str) -> Vec<(usize, usize)> {
    static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&format!(r"(?:^|{WORD_LEAD})(/[a-zA-Z][a-zA-Z0-9.:\-_]*)")).expect("valid slash token pattern")
    });
    if !text.contains('/') {
        return Vec::new();
    }
    TOKEN
        .captures_iter(text)
        .filter_map(|captures| captures.get(1))
        .map(|token| (token.start(), token.start() + token.as_str().trim_end_matches('.').len()))
        .collect()
}

fn on_word_edges(text: &str, start: usize, end: usize) -> bool {
    (start == 0 || text[..start].chars().next_back().is_some_and(js_space)) && (end == text.len() || text[end..].chars().next().is_some_and(js_space))
}

const AT: u16 = b'@' as u16;
const QUOTE: u16 = b'"' as u16;
const NEWLINE: u16 = b'\n' as u16;

fn unit_space(unit: u16) -> bool {
    char::from_u32(unit.into()).is_some_and(js_space)
}

fn unit_lead(unit: u16) -> bool {
    unit_space(unit) || matches!(unit, 0x3002 | 0x3001 | 0xff1f | 0xff01)
}

fn word_at(text: &[u16], index: usize) -> bool {
    text.get(index).is_some_and(|&unit| unit < 0x80 && ((unit as u8).is_ascii_alphanumeric() || unit == u16::from(b'_')))
}

fn index_of(text: &[u16], unit: u16, from: usize) -> Option<usize> {
    text.get(from..)?.iter().position(|&found| found == unit).map(|at| at + from)
}

fn starts_with_at(text: &[u16], at: usize, prefix: &str) -> bool {
    let prefix: Vec<u16> = prefix.encode_utf16().collect();
    text.get(at..at + prefix.len()).is_some_and(|slice| slice == prefix.as_slice())
}

fn code_point_run(text: &[u16], at: usize, max: usize, accept: impl Fn(char) -> bool) -> (usize, usize) {
    let (mut end, mut count) = (at, 0);
    for decoded in char::decode_utf16(text[at..].iter().copied()) {
        let Ok(c) = decoded else { break };
        if count == max || !accept(c) {
            break;
        }
        end += c.len_utf16();
        count += 1;
    }
    (end, count)
}

fn link_mention_end(text: &[u16], at: usize) -> Option<usize> {
    if !starts_with_at(text, at, "@[") {
        return None;
    }
    let (label_end, label) = code_point_run(text, at + 2, usize::MAX, |c| !matches!(c, '[' | ']' | '\n'));
    if !(1..=200).contains(&label) || !starts_with_at(text, label_end, "](") {
        return None;
    }
    let target = label_end + 2;
    let close = if starts_with_at(text, target, "claude-ref:") {
        let (ref_end, ref_len) = code_point_run(text, target + 11, usize::MAX, |c| c.is_ascii_alphanumeric() || ":_.=;-".contains(c));
        if ref_len > 161 || !starts_with_at(text, ref_end, " \"") {
            return None;
        }
        let (title_end, title) = code_point_run(text, ref_end + 2, usize::MAX, |c| !matches!(c, '"' | '\n'));
        if !(1..=200).contains(&title) || text.get(title_end) != Some(&QUOTE) {
            return None;
        }
        title_end + 1
    } else if starts_with_at(text, target, "https://docs.google.com/") {
        let kind = target + 24;
        let after_kind = ["document", "spreadsheets", "presentation"].iter().find(|kind_name| starts_with_at(text, kind, kind_name)).map(|kind_name| kind + kind_name.len())?;
        if !starts_with_at(text, after_kind, "/d/") {
            return None;
        }
        let (id_end, id) = code_point_run(text, after_kind + 3, usize::MAX, |c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        if id < 16 {
            return None;
        }
        id_end
    } else {
        return None;
    };
    (text.get(close) == Some(&u16::from(b')'))).then_some(close + 1)
}

fn earlier(a: Option<usize>, b: Option<usize>) -> Option<usize> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, None) => a,
        (None, b) => b,
    }
}

fn line_end(text: &[u16], at: usize) -> usize {
    index_of(text, NEWLINE, at).unwrap_or(text.len())
}

struct Span {
    start: usize,
    end: usize,
    closed: bool,
}

fn add_span(spans: &mut Vec<Span>, start: usize, end: usize, closed: bool) {
    while spans.last().is_some_and(|span| span.start >= start) {
        spans.pop();
    }
    if let Some(last) = spans.last_mut().filter(|last| last.end > start) {
        if end > last.end {
            last.end = end;
            last.closed = closed;
        }
        return;
    }
    spans.push(Span { start, end, closed });
}

fn looks_like_path(text: &[u16], from: usize, close: usize) -> bool {
    let next = text.get(close + 1).copied();
    !text.get(from..close).unwrap_or(&[]).iter().copied().any(unit_space)
        && (next == Some(u16::from(b'/')) || next == Some(u16::from(b'.')) && word_at(text, close + 2))
}

fn mask_mentions(text: &[u16]) -> Vec<u16> {
    if !text.windows(2).any(|pair| pair == [AT, u16::from(b'[')]) {
        return text.to_vec();
    }
    let unit = |at: usize| text.get(at).copied();
    let is = |at: usize, c: u8| unit(at) == Some(u16::from(c));
    let mut spans: Vec<Span> = Vec::new();
    let (mut open_label, mut ref_start, mut parens, mut depth) = (None::<usize>, None::<usize>, 0usize, 0usize);
    let (mut carried, mut mention, mut first_bracket, mut linked, mut bracket) = (None::<usize>, None::<usize>, None::<usize>, false, None::<usize>);
    let mut e = 0;
    while e < text.len() {
        let t = text[e];
        if t == NEWLINE {
            carried = if depth > 0 { earlier(carried, open_label) } else { None };
            open_label = None;
            first_bracket = None;
            bracket = None;
            ref_start = None;
            parens = 0;
            e += 1;
            continue;
        }
        let r = unit(e + 1);
        let r_is = |c: u8| r == Some(u16::from(c));
        if t == u16::from(b'\\') && (r_is(b'(') || r_is(b')') || r_is(b'\\') || r_is(b'[') || r_is(b']') && !is(e + 2, b'(')) {
            if r_is(b']') {
                if let Some(start) = carried {
                    add_span(&mut spans, start, e + 2, true);
                }
                if let Some(start) = bracket.take() {
                    add_span(&mut spans, start, e + 2, true);
                }
            }
            e += 2;
            continue;
        }
        if t == AT && r_is(b'[') {
            mention = earlier(mention, Some(e));
            let found = link_mention_end(text, e);
            let held = earlier(carried, open_label);
            let start = mention.unwrap_or(e);
            match found {
                Some(end) if held.is_none() => {
                    add_span(&mut spans, start, end, true);
                    ref_start = earlier(ref_start, Some(e));
                    linked = true;
                    e = end;
                }
                Some(_) => {
                    e = line_end(text, e);
                    add_span(&mut spans, start, e, false);
                    linked = true;
                }
                None => {
                    if open_label.is_none() && carried.is_none() {
                        open_label = mention;
                        first_bracket = Some(e);
                    }
                    bracket = Some(e);
                    depth += 1;
                    e += 2;
                }
            }
            continue;
        }
        if t == u16::from(b'[') && depth > 0 {
            depth += 1;
        } else if t == u16::from(b']') && depth > 0 {
            depth -= 1;
            if let Some(start) = carried.filter(|_| !r_is(b'(')) {
                add_span(&mut spans, start, e + 1, true);
            }
            if let Some(start) = bracket.filter(|&start| !r_is(b'(') && !looks_like_path(text, start + 2, e)) {
                add_span(&mut spans, start, e + 1, true);
            }
            bracket = None;
            if depth == 0 && !r_is(b'(') {
                if let Some(start) = first_bracket.filter(|&start| !looks_like_path(text, start + 2, e)) {
                    add_span(&mut spans, start, e + 1, true);
                }
                open_label = None;
                carried = None;
                first_bracket = None;
            }
        }
        let claude_ref = t == u16::from(b']') && starts_with_at(text, e, "](claude-ref:");
        if let Some(start) = mention.filter(|_| claude_ref || t == u16::from(b']') && starts_with_at(text, e, "](https://docs.google.com/")) {
            let close: Vec<u16> = (if claude_ref { "\")" } else { ")" }).encode_utf16().collect();
            let found = text[e..].windows(close.len()).position(|window| window == close.as_slice()).map(|at| at + e);
            e = line_end(text, found.unwrap_or(text.len()));
            add_span(&mut spans, start, e, false);
            linked = true;
            continue;
        }
        let closing_paren = t == u16::from(b')') && parens == 0;
        if t == u16::from(b']') && r_is(b'(') || t == QUOTE && r_is(b')') || closing_paren {
            let mut start = earlier(earlier(carried, open_label), if closing_paren { None } else { ref_start });
            if start.is_none() && linked && t == QUOTE {
                start = mention;
            }
            if let Some(start) = start {
                let from = e;
                e = line_end(text, e);
                add_span(&mut spans, start, e, false);
                if starts_within(&text[from..e], "](claude-ref:") {
                    linked = true;
                }
                continue;
            }
        }
        if t == u16::from(b'(') {
            parens += 1;
        } else if t == u16::from(b')') && parens > 0 {
            parens -= 1;
        }
        e += 1;
    }
    let mut masked: Vec<u16> = Vec::with_capacity(text.len());
    let mut copied = 0;
    for span in &spans {
        masked.extend_from_slice(&text[copied..span.start]);
        masked.push(AT);
        let body_end = if span.closed { span.end - 1 } else { span.end };
        masked.extend(text[span.start + 1..body_end].iter().map(|&unit| if unit == NEWLINE { NEWLINE } else { u16::from(b' ') }));
        if span.closed {
            masked.push(text[span.end - 1]);
        }
        copied = span.end;
    }
    masked.extend_from_slice(&text[copied..]);
    let linked_text = masked;
    let mut out: Vec<u16> = Vec::with_capacity(text.len());
    let (mut copied, mut seen_close, mut last_close) = (0usize, None::<usize>, None::<usize>);
    for t in 0..text.len().saturating_sub(1) {
        if !(text[t] == AT && text[t + 1] == QUOTE && (t == 0 || unit_lead(text[t - 1]))) {
            continue;
        }
        let Some(r) = index_of(text, QUOTE, t + 2) else { break };
        let fresh = seen_close.is_none_or(|seen| t > seen);
        if fresh {
            seen_close = Some(r);
        }
        if last_close.is_some_and(|close| t < close) || linked_text[t + 1] != QUOTE {
            continue;
        }
        last_close = Some(r);
        if !fresh || linked_text[r] != QUOTE {
            out.extend_from_slice(&linked_text[copied..t + 1]);
            out.extend(linked_text[t + 1..r].iter().map(|&unit| if unit == NEWLINE { NEWLINE } else { u16::from(b' ') }));
            copied = r;
        }
    }
    out.extend_from_slice(&linked_text[copied..]);
    out
}

fn starts_within(text: &[u16], needle: &str) -> bool {
    let needle: Vec<u16> = needle.encode_utf16().collect();
    text.windows(needle.len()).any(|window| window == needle.as_slice())
}

fn short_ref_end(text: &[u16], at: usize) -> Option<usize> {
    let mut at = at;
    while matches!(text.get(at), Some(&unit) if unit == u16::from(b' ') || unit == u16::from(b'\t')) {
        at += 1;
    }
    if text.get(at) != Some(&u16::from(b'[')) {
        return None;
    }
    let digits = text[at + 1..].iter().take_while(|&&unit| matches!(unit, 0x30..=0x39 | 0x61..=0x66)).count();
    let close = at + 1 + digits;
    ((6..=12).contains(&digits) && text.get(close) == Some(&u16::from(b']'))).then_some(close + 1)
}

fn mention_tokens(text: &str) -> Vec<String> {
    let source: Vec<u16> = text.encode_utf16().collect();
    let o = mask_mentions(&source);
    let mut mentions = Vec::new();
    let (mut resume, mut word_end, mut last_edge) = (0usize, None::<usize>, None::<usize>);
    let (mut ref_edges, mut next_edge): (Vec<usize>, usize) = (Vec::new(), 0);
    let mut cursor = index_of(&o, AT, 0);
    while let Some(z) = cursor {
        cursor = index_of(&o, AT, (z + 1).max(resume));
        if z > 0 && !unit_lead(o[z - 1]) {
            continue;
        }
        let te = z + 1;
        let mut end = None;
        if o.get(te) == Some(&QUOTE) {
            if let Some(close) = index_of(&o, QUOTE, te + 1).filter(|&close| close > te + 1) {
                end = Some(close + 1);
            }
        }
        let end = match end {
            Some(end) => end,
            None => {
                if word_end.is_none_or(|word_end| te >= word_end) {
                    let found = o.get(te..).and_then(|rest| rest.iter().position(|&unit| unit_space(unit))).map_or(o.len(), |at| at + te);
                    word_end = Some(found);
                    last_edge = None;
                    ref_edges.clear();
                    next_edge = 0;
                    for se in te + 1..=found {
                        if word_at(&o, se - 1) != word_at(&o, se) {
                            last_edge = Some(se);
                            if short_ref_end(&o, se).is_some() {
                                ref_edges.push(se);
                            }
                        }
                    }
                }
                while ref_edges.get(next_edge).is_some_and(|&edge| edge <= te) {
                    next_edge += 1;
                }
                match ref_edges.get(next_edge).copied().or(last_edge) {
                    Some(end) if end > te => end,
                    _ => continue,
                }
            }
        };
        resume = short_ref_end(&o, end).unwrap_or(end);
        cursor = index_of(&o, AT, (z + 1).max(resume));
        mentions.push(String::from_utf16_lossy(&o[z..resume]));
    }
    mentions
}

#[cfg(test)]
mod tests {
    use super::*;

    fn piped(typed: &str, sent: &str) -> PipedLaunchPrompt {
        PipedLaunchPrompt::new(typed, sent).expect("the pipe added text")
    }

    #[test]
    fn piped_input_joins_the_typed_prompt_on_its_own_line() {
        assert_eq!(join_input("", "hi\n"), "hi\n");
        assert_eq!(join_input("explain", "fn main() {}"), "explain\nfn main() {}");
        assert_eq!(join_input("explain", ""), "explain");
        assert_eq!(PipedLaunchPrompt::new("explain", "explain"), None);
        assert_eq!(PipedLaunchPrompt::new("explain", " explain\n"), None);
        assert_eq!(PipedLaunchPrompt::new("", "hi\n"), Some(PipedLaunchPrompt { sent: "hi\n".into(), typed: String::new() }));
    }

    #[test]
    fn a_piped_command_is_sent_as_text_with_the_notice() {
        let launch = piped("", "/cost\n");
        assert!(launch.skips_slash_commands("/cost\n"));
        assert!(launch.slash_sent_as_text("/cost\n"));
        let path = piped("", "/tmp/notes.txt\n");
        assert!(path.skips_slash_commands("/tmp/notes.txt\n"));
        assert!(!path.slash_sent_as_text("/tmp/notes.txt\n"));
        assert!(!piped("", "hi\n").skips_slash_commands("hi\n"));
    }

    #[test]
    fn a_typed_command_keeps_running_with_the_piped_text_as_arguments() {
        let launch = piped("/review", "/review\nsome diff");
        assert!(!launch.skips_slash_commands("/review\nsome diff"));
        assert!(!launch.slash_sent_as_text("/review\nsome diff"));
        assert!(launch.skips_slash_commands("/review again"));
        assert!(!piped("summarize", "summarize\n/cost").skips_slash_commands("summarize\n/cost"));
        assert!(!piped("/srv:p (MCP)", "/srv:p (MCP)\nx").skips_slash_commands("/srv:p (MCP)\nx"));
        assert!(piped("/srv:p", "/srv:p (MCP) x").skips_slash_commands("/srv:p (MCP) x"));
    }

    #[test]
    fn a_description_labels_what_the_pipe_carried() {
        let typed_command = piped("/review", "/review\nsome diff");
        assert_eq!(typed_command.as_description("/review\nsome diff"), PipedText {
            text: "/review\nPasted text: some diff".into(),
            not_typed: false,
            notice: Some("Sent /review with \"Pasted text:\" before its arguments \u{b7} type arguments instead of piping".into()),
        });
        let with_args = piped("/review pr 12", "/review pr 12 notes");
        assert_eq!(with_args.as_description("/review pr 12 notes"), PipedText {
            text: "/review pr 12 Pasted text: notes".into(),
            not_typed: false,
            notice: None,
        });
        let glued = piped("/review", "/reviewnotes");
        assert_eq!(glued.as_description("/reviewnotes").text, "/review Pasted text: notes");
        let piped_command = piped("", "/cost\n");
        assert_eq!(piped_command.as_description("/cost\n"), PipedText {
            text: "Pasted text:\n/cost\n".into(),
            not_typed: true,
            notice: Some(SLASH_AS_TEXT_NOTICE.into()),
        });
        let piped_path = piped("", "/tmp/a b");
        assert_eq!(piped_path.as_description("/tmp/a b"), PipedText { text: "Pasted text:\n/tmp/a b".into(), not_typed: true, notice: None });
        let mention = piped("", "look at @src/main.rs please");
        assert_eq!(mention.as_description("look at @src/main.rs please").notice.as_deref(), Some(MENTIONS_NOTICE));
        let skill = piped("run /deploy now", "run /deploy now\nlog");
        assert_eq!(skill.as_description("run /deploy now\nlog").notice.as_deref(), Some(MENTIONS_NOTICE));
        let plain = piped("summarize", "summarize\nhello");
        assert_eq!(plain.as_description("summarize\nhello"), PipedText { text: "summarize\nhello".into(), not_typed: true, notice: None });
    }

    #[test]
    fn reminders_around_the_text_do_not_hide_a_slash_line() {
        assert_eq!(without_reminders("<system-reminder>x</system-reminder>\n/cost"), "/cost");
        assert_eq!(without_reminders("/cost\n<system-reminder>x</system-reminder>"), "/cost");
        assert_eq!(without_reminders("<system-reminder>x</system-reminder>"), "<system-reminder>x</system-reminder>");
        assert_eq!(without_reminders(" plain "), " plain ");
    }

    #[test]
    fn mentions_end_at_the_last_word_edge_and_keep_a_short_reference() {
        assert_eq!(mention_tokens("see @src/main.rs, then"), vec!["@src/main.rs"]);
        assert_eq!(mention_tokens("a@b @\"my file.txt\" x"), vec!["@\"my file.txt\""]);
        assert_eq!(mention_tokens("@notes [abc1234] tail"), vec!["@notes [abc1234]"]);
        assert_eq!(mention_tokens("\u{3002}@x"), vec!["@x"]);
        assert!(mention_tokens("mail me@host").is_empty());
        let link = "@[My doc](claude-ref:abc \"Title here\") @next";
        assert_eq!(mention_tokens(link), vec!["@next"]);
    }

    #[test]
    fn slash_tokens_stop_before_trailing_dots() {
        let text = "use /deploy. or /fix:it";
        let tokens: Vec<&str> = slash_tokens(text).into_iter().map(|(start, end)| &text[start..end]).collect();
        assert_eq!(tokens, vec!["/deploy", "/fix:it"]);
        assert!(slash_tokens("a/b").is_empty());
        assert!(on_word_edges("run /deploy now", 4, 11));
        assert!(!on_word_edges("run /deploy. now", 4, 11));
    }
}
