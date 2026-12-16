use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::bash_ast::jsre::{re, Re};
use crate::scheduled_firing::{first_line_width, truncate_width};

pub(crate) const FIELD_UNITS: usize = 800;
pub(crate) const CLASSIFIER_TAIL_UNITS: usize = 2000;

pub const SUBSCRIPTION_PAST_DUE: &str = "Claude Code can't use your Claude subscription, usually because a payment is past due \u{b7} Pay or renew at https://claude.ai/settings/billing (if you just paid, try again shortly), or use an Anthropic API key instead";
pub const CONSOLE_SIGN_IN_NOT_CONSOLE: &str = "Claude Code can't use the Anthropic Console sign-in saved on this computer, usually because it isn't for a Console account \u{b7} Run /login and select \"Claude account with subscription\", or set up a Console account at https://platform.claude.com and run /login again, or use an Anthropic API key instead";
pub const CONSOLE_SIGN_IN_ASK_ADMIN: &str = "Claude Code can't use the Anthropic Console sign-in saved on this computer, usually because it isn't for a Console account \u{b7} Run /login and sign in with a Console account \u{b7} To get one, go to https://platform.claude.com or ask your administrator";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Classified {
    pub state: String,
    pub tempo: String,
    pub detail: String,
    pub needs: Option<String>,
    pub result: Option<String>,
    pub branch: Option<&'static str>,
}

impl Classified {
    fn new(branch: &'static str, state: &str, tempo: &str, detail: String) -> Self {
        Self { state: state.into(), tempo: tempo.into(), detail, needs: None, result: None, branch: Some(branch) }
    }

    fn needing(mut self, needs: String) -> Self {
        self.needs = Some(needs);
        self
    }

    fn resulting(mut self, result: String) -> Self {
        self.result = Some(result);
        self
    }

    pub fn patch(&self) -> Value {
        let finished = matches!(self.state.as_str(), "done" | "failed" | "stopped");
        let tempo = if finished { "idle" } else { self.tempo.as_str() };
        json!({
            "state": self.state,
            "tempo": tempo,
            "detail": self.detail,
            "needs": self.needs.as_ref().filter(|_| tempo == "blocked"),
            "output": self.result.as_ref().map_or(Value::Null, |result| json!({"result": result})),
        })
    }
}

pub(crate) fn cap_units(text: &str, units: usize) -> String {
    if text.encode_utf16().count() <= units {
        return text.to_string();
    }
    let keep = units.saturating_sub(1);
    let mut used = 0;
    let mut out = String::new();
    for c in text.chars() {
        if used + c.len_utf16() > keep {
            break;
        }
        used += c.len_utf16();
        out.push(c);
    }
    out.push('\u{2026}');
    out
}

fn units_back(text: &str, end: usize, units: usize) -> usize {
    let mut used = 0;
    for (index, c) in text[..end].char_indices().rev() {
        used += c.len_utf16();
        if used > units {
            return index + c.len_utf8();
        }
    }
    0
}

fn open_fence(text: &str, at: usize) -> Option<(u8, usize)> {
    let bytes = text.as_bytes();
    let find = |from: usize, needle: &str| text.get(from..).and_then(|rest| rest.find(needle)).map(|i| i + from);
    let (mut open, mut length) = (None::<u8>, 0usize);
    let mut cursor = 0usize;
    let mut backticks = find(0, "```");
    let mut tildes = find(0, "~~~");
    while cursor < at {
        if backticks.is_some_and(|i| i < cursor) {
            backticks = find(cursor, "```");
        }
        if tildes.is_some_and(|i| i < cursor) {
            tildes = find(cursor, "~~~");
        }
        let next = match (backticks, tildes) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) | (None, Some(a)) => a,
            (None, None) => break,
        };
        if next >= at {
            break;
        }
        let marker = bytes[next];
        let mut before = next as isize - 1;
        let mut spaces = 0;
        while before >= 0 && bytes[before as usize] == b' ' && spaces < 3 {
            before -= 1;
            spaces += 1;
        }
        let line_start = before < 0 || bytes[before as usize] == b'\n';
        let mut run = 3;
        cursor = next + 3;
        while cursor < bytes.len() && bytes[cursor] == marker {
            cursor += 1;
            run += 1;
        }
        if !line_start {
            continue;
        }
        match open {
            None => (open, length) = (Some(marker), run),
            Some(held) if held == marker && run >= length => (open, length) = (None, 0),
            Some(_) => {}
        }
    }
    open.map(|marker| (marker, length))
}

fn in_fence(text: &str, at: usize) -> bool {
    open_fence(text, at).is_some()
}

pub(crate) fn closing_fence(text: &str) -> String {
    open_fence(text, text.len()).map_or_else(String::new, |(marker, length)| format!("{}\n", (marker as char).to_string().repeat(length)))
}

macro_rules! js {
    ($name:ident, $src:expr, $flags:expr) => {
        static $name: LazyLock<Re> = LazyLock::new(|| re($src, $flags));
    };
}

js!(FAILED_MARK, r"(?:^|\n)\s*failed\s*[:\u2014\u2013-]\s*(.{3,200}?)(?=\n|$)", "gi");
js!(NEEDS_INPUT_MARK, r"(?:^|\n)\s*needs input\s*[:\u2014\u2013-]\s*(.{3,200}?)(?=\n|$)", "gi");
js!(BLOCKED_MARK, r"(?:^|\n)\s*blocked\s*[:\u2014\u2013-]\s*(.{3,200}?)(?=\n|$)", "gi");
js!(IM_BLOCKED_MARK, r"\bI'?m blocked\s*[:\u2014\u2013-]\s*(.{3,200}?)(?=\n|$)", "gi");
js!(RESULT_LINE, r"(?:^|\n)\s*result:\s*(.+?)\s*(?:\n|$)", "gi");
js!(NEXT_LINE, r"(?:^|\n)\s*next:\s*\S", "gi");
js!(NOTHING_NEEDED, r"\bnothing (?:needed|required) from you\b|\bno(?: user)? action (?:needed|required)\b", "i");
js!(PARAGRAPHS, r"\n\s*\n", "");
js!(WAIT_EXTERNAL, r"\b(?:waiting (?:for|on)|pending)\s+(?:the\s+)?(?:CI|build|tests?|reviewer|deploy(?:ment)?|workflow|checks?|rollout|merge queue)\b", "i");
js!(ASK_VERB, r"\b(please (?:run|provide|confirm|clarify|choose|let me know)|let me know (?:which|what|how|when)|which (?:option|approach|one)|should I (?:proceed|continue|use))\b", "i");
js!(AUTH_PROSE, r"\b(not logged in|please run \/login|authentication failed|invalid api key|oauth token (?:expired|revoked)|credit balance (?:is )?too low|usage limit reached|mcp (?:server )?(?:authentication|auth|authorization|unauthorized)|mcp (?:server )?(?:credential|token) (?:missing|expired|invalid)|401 unauthorized|403 forbidden|token (?:has )?expired|bad credentials|gh auth login|gcloud auth login|aws (?:sso )?login)\b", "i");
js!(OFFER, r"\b(?:want|like) me to\b|\b(?:shall|should) I also\b", "i");
js!(WORKING_VERB, r"^(?:(?:Now|Next|Then|Alright|OK|Okay|Right|Good|First|Also),?\s+)?(?:Let me (?!know\b)|(?:I(?:'?ll| will) |I'?m going to |Going to )(?!need\b|require\b|wait\b|leave\b|hold\b|skip\b|stop\b)|Proceeding |Moving (?:on|to)\b|Continuing |Starting |Trying |Checking |Looking |Searching |Reading |Investigating |Running |Re-?running |Building |Rebuilding |Installing |Fetching |Applying |Fixing |Patching |Updating |Adding |Removing |Deleting |Importing |Refactoring |Rewriting |Writing |Grepping |Scanning |Wrapping |Switching |Testing |Verifying |Regenerating |Pushing |Pulling |Reviewing |Examining |Loading |Compiling |Parsing |Analyzing |Tracing |Exploring )", "i");
js!(WORKING_LATER, r"\b(?:once |when |after |until |as soon as )(?:you|it|the|that|this|they)\b|\bagain in\b|\bcheck back\b|\bin ~?\d+\s*(?:s(?:ec(?:ond)?s?)?|m(?:in(?:ute)?s?)?|h(?:ours?|rs?)?)\b|\bthen\.?\s*$|\bwhichever you\b|\bhold(?:ing)? for your\b|\b(?:to|and) wait for\b|\bgive it (?:more |some )?time\b|\bif (?:you(?:'d| want| prefer| need|'re)?|that(?:'s| helps| works)?|useful|needed|helpful|desired)\b|\b(?:isn'?t|not|won'?t) going to work\b", "i");
js!(AGENTS_STATUS, r"^(?:(?:\*\*)?[1-9]\d* (?:agent|cron|task|fork|job|worker|PR|check)s? (?:in flight|remaining|active|still (?:running|working)|pending|running|launched)\b|(?:Continuous )?(?:[Ll]oop|[Cc]rons?|[Bb]abysit) (?:active|healthy|continuing|running|will keep|continues)\b|Waiting for (?:the )?(?:agent|cron|task|fork|worker|job|remaining|them)s?\b|Agents? will report back\b|Waiting\.?$)", "");
js!(CHECK_BACK, r"^(?:I will|I'll|Will) (?:check back|re-?check|poll|look again|retry|re-?run|try again) (?:(?:when|once|after|until) (?!your?\b)|in\b|again\b)", "i");
js!(CANT_PROCEED, r"^I (?:can(?:'?t|not)|am unable to) (?:proceed|continue|make (?:any )?progress|complete|fix this)\b", "i");
js!(GIVING_UP, r"^(?:Giving up|I(?:'m| am) giving up|The task is not actionable)\b", "i");
js!(PUSHED, r"^(?:Pushed (?:to `|`[0-9a-f]{7,})|Committed as `?[0-9a-f]{7,}\b|Commit: `?[0-9a-f]{7,}\b|(?:Opened|Created) PR #?\d)", "");
js!(READY_FOR, r"^Ready (?:for review|to (?:upload|merge|ship|land))\b", "");
js!(VERDICT, r"^VERDICT: (?:PASS|FAIL)\b", "");
js!(PLEASE_DO, r"^Please (?:start|run|provide|grant|export|add|install|configure|give me|paste|point me|set (?:the |up |`?[A-Z][A-Z0-9_]+\b))", "");
js!(STOPPING_HERE, r"^(?:Stopping here|I've stopped here|Parked (?:the|this) branch|Paused here)(?:\.|$| \u2014| -| until| pending| since| because)", "i");
js!(AFTER_VERB, r"^\s+(?:will|would|is|are|was|were|has|have|had|can|should|gets?|go(?:es)?|stays?|shows?)\b", "i");
js!(SENTENCE_GAP, r"[.!?](?:\*\*|\))?\s+|\n", "g");
js!(SENTENCE_END, r#"[.!?](?:\*\*|\)|["'\u2019\u201D])*(?=\s|$)|\n"#, "");
js!(CLAUSE, r"[,;:\u2014\u2013(]|\s-\s|\b(?:and|but|so|while)\b", "i");
js!(LIST_LINE, r"^(?:```|~~~|[-+>|@]|[*\u2022]\s|\d+[.)]\s|#{1,6}\s)|:(?:\*\*)?$", "");
js!(NEGATED, r"\b(?:no|not|nothing|none|never|nobody|neither|nor)\b|n['\u2019]t\b", "i");
js!(OPTIONAL, r"\bif you(?:['\u2019]d like| want| prefer| like)\b|\bI can also\b|\bhappy to\b|\boptionally\b", "i");
js!(CONDITIONAL, r"\b(?:once|when|after|until|as soon as)\s+(?:it|the|that|this|they)\b|\b(?:will|['\u2019]ll)\s+be\s+(?:ready|pending)\b", "i");
js!(DEFERRED, r"\bnext check\b|\bagain in\b|\bre-?poll|\bpoll(?:ing)? again\b|\bshepherding\b|\b(?:check(?:ing)? (?:back|again)|re-?check(?:ing)?|report(?:ing)?(?: back)?) (?:in|when|once|after)\b(?! you)", "i");
js!(THREAD_LINK, r"^[\s,]*(?:there,?\s+)?in \[[^\]\n]{1,200}\]\(#cmsg_[^)/\s]+\)\s*$", "");
const ASK_LEAD: &str = r"(?:\*\*|\()?(?:(?:I['\u2019]?m|I am|still|now|currently|just)\s+)*$";
static ASK_ALONE: LazyLock<Re> = LazyLock::new(|| re(&format!(r"^\s*(?:result:\s*)?{ASK_LEAD}"), "i"));
static ASK_AFTER_PUNCT: LazyLock<Re> = LazyLock::new(|| re(&format!(r"(?:[:;,\u2014\u2013]|\s-|\s\()\s*{ASK_LEAD}"), "i"));
static ASK_SUBJECT: LazyLock<Re> = LazyLock::new(|| re(&format!(r"(?:^|[^\p{{L}}\p{{N}}\s]|\b(?:is|are|am|be|been|and|but|or)|['\u2019](?:s|re|m))\s*{ASK_LEAD}"), "iu"));
js!(TRAILING_SPACE, r"^\s*(?:\*\*|\))?\s*$", "");
js!(READY_WORD, r"^ready\b", "i");
js!(AS_BEFORE, r"\bas\s+$", "i");
js!(NOT_AN_ASK_BEFORE, r#"(?:["'\u201C\u2018\x60]|\b(?:not|no longer|nothing(?: is|['\u2019]s)?|without|instead of|rather than|was|were|had been)\s+|n['\u2019]t\s+)$"#, "i");
js!(APPROVAL_ASK, r"\b(?:awaiting|waiting (?:for|on)|pending|ready for)\s+your\s+(?:approval|confirmation|go[- ]ahead|ok(?:ay)?\b|sign[- ]?off|green light)", "gi");
js!(USER_ASK, r"\b(?:(?:awaiting|waiting (?:for|on)|pending|ready for)\s+your\s+(?:approval|confirmation|go[- ]ahead|ok(?:ay)?\b|sign[- ]?off|green light)|(?:awaiting|waiting (?:for|on)|pending)\s+(?:your\s+(?:feedback|input|decision|response|direction|guidance)|you\b|the user\b))", "gi");

fn asks_from(pattern: &Re, text: &str, from: usize) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut at = from;
    while at <= text.len() {
        let Some((start, end)) = pattern.find_from(text, at) else { break };
        if NOT_AN_ASK_BEFORE.is_match(&text[..start]) {
            at = next_char(text, start);
            continue;
        }
        out.push((start, end));
        at = if end == start { next_char(text, end) } else { end };
    }
    out
}

fn next_char(text: &str, at: usize) -> usize {
    text[at..].chars().next().map_or(at + 1, |c| at + c.len_utf8())
}

struct Marker {
    state: &'static str,
    capture: String,
    index: usize,
    end: usize,
}

fn latest_marker(whole: &str, part: &str, offset: usize) -> Option<Marker> {
    let mut found: Option<Marker> = None;
    for (state, pattern) in [("failed", &*FAILED_MARK), ("blocked", &*NEEDS_INPUT_MARK), ("blocked", &*BLOCKED_MARK), ("blocked", &*IM_BLOCKED_MARK)] {
        for groups in pattern.captures_all(part) {
            let Some((start, end)) = groups[0] else { continue };
            if in_fence(whole, offset + start) {
                continue;
            }
            if found.as_ref().is_none_or(|held| start > held.index) {
                let capture = groups.get(1).copied().flatten().map_or("", |(a, b)| &part[a..b]).trim().to_string();
                found = Some(Marker { state, capture, index: start, end });
            }
        }
    }
    found
}

struct Around<'a> {
    before: &'a str,
    previous: &'a str,
    after: &'a str,
    end: usize,
}

fn around(text: &str, start: usize, end: usize) -> Around<'_> {
    let window_start = units_back(text, start, 800);
    let window = &text[window_start..start];
    let gaps = SENTENCE_GAP.find_all(window);
    let (before, previous) = match gaps.last() {
        Some(&(gap_start, gap_end)) => {
            let previous_start = gaps.len().checked_sub(2).map_or(0, |i| gaps[i].1);
            (&window[gap_end..], &window[previous_start..(gap_start + 1).min(window.len())])
        }
        None => (window, ""),
    };
    let rest = &text[end..];
    let (after_end, sentence_end) = match SENTENCE_END.find_from(rest, 0) {
        Some((a, b)) => (end + a, end + b),
        None => (text.len(), text.len()),
    };
    Around { before, previous, after: &text[end..after_end], end: sentence_end }
}

#[derive(PartialEq)]
enum AskKind {
    NotAnAsk,
    Defer,
    Ask,
}

fn ask_kind(text: &str, start: usize, matched: &str, around: &Around<'_>) -> AskKind {
    let clause = CLAUSE.split_last(around.before);
    if NEGATED.is_match(clause)
        || CONDITIONAL.is_match(&format!("{clause}{matched}"))
        || OPTIONAL.is_match(around.before)
        || OFFER.is_match(around.before)
        || around.previous.ends_with('?') && OFFER.is_match(around.previous)
    {
        return AskKind::NotAnAsk;
    }
    if DEFERRED.is_match(&text[start..]) { AskKind::Defer } else { AskKind::Ask }
}

trait SplitLast {
    fn split_last<'a>(&self, text: &'a str) -> &'a str;
}

impl SplitLast for Re {
    fn split_last<'a>(&self, text: &'a str) -> &'a str {
        self.find_all(text).last().map_or(text, |&(_, end)| &text[end..])
    }
}

fn continues_after(text: &str, at: usize) -> bool {
    let Some((gap, _)) = PARAGRAPHS.find_from(&text[at..], 0) else { return false };
    let mut line_start = at + gap + 1;
    for line in text[line_start..].split('\n') {
        let start = line_start;
        line_start += line.len() + 1;
        let trimmed = line.trim();
        if !trimmed.is_empty() && !LIST_LINE.is_match(trimmed) && !in_fence(text, start) {
            return true;
        }
    }
    false
}

enum ApprovalAsk {
    Ask(String),
    Stale,
}

fn approval_ask(text: &str, from: usize, linked_threads: bool) -> Option<ApprovalAsk> {
    let mut stale = false;
    for (start, end) in asks_from(&APPROVAL_ASK, text, from) {
        if in_fence(text, start) {
            continue;
        }
        let near = around(text, start, end);
        let matched = &text[start..end];
        let leads = ASK_ALONE.is_match(near.before)
            || TRAILING_SPACE.is_match(near.after)
                && (ASK_AFTER_PUNCT.is_match(near.before) || READY_WORD.is_match(matched) && !AS_BEFORE.is_match(near.before));
        if !leads {
            continue;
        }
        match ask_kind(text, start, matched, &near) {
            AskKind::NotAnAsk => continue,
            AskKind::Defer => return None,
            AskKind::Ask => {}
        }
        if linked_threads && THREAD_LINK.is_match(near.after) {
            stale = true;
            continue;
        }
        if continues_after(text, start) {
            stale = true;
            continue;
        }
        let mut needs = text[start..near.end].trim();
        if needs.ends_with("**") && needs.split("**").count() % 2 == 0 {
            needs = &needs[..needs.len() - 2];
        } else if needs.ends_with(')') && needs.matches(')').count() > needs.matches('(').count() {
            needs = &needs[..needs.len() - 1];
        }
        return Some(ApprovalAsk::Ask(cap_units(needs, FIELD_UNITS)));
    }
    stale.then_some(ApprovalAsk::Stale)
}

pub fn preclassify(text: &str, linked_threads: bool) -> Option<Classified> {
    let whole = text.trim();
    if whole.is_empty() {
        return None;
    }
    let tail_start = units_back(whole, whole.len(), 800);
    let tail = &whole[tail_start..];
    let mut result_line: Option<(usize, usize, String)> = None;
    for groups in RESULT_LINE.captures_all(tail) {
        let Some((start, end)) = groups[0] else { continue };
        if !in_fence(whole, tail_start + start) {
            let capture = groups.get(1).copied().flatten().map_or("", |(a, b)| &tail[a..b]).to_string();
            result_line = Some((start, end, capture));
        }
    }
    let (rest, rest_offset) = match &result_line {
        Some((_, end, _)) => (&tail[*end..], tail_start + end),
        None => (tail, tail_start),
    };
    let marker = latest_marker(whole, rest, rest_offset);
    if let (Some((start, _, capture)), None) = (&result_line, &marker) {
        let result = cap_units(capture, FIELD_UNITS);
        if NEXT_LINE.find_all(rest).iter().any(|&(at, _)| !in_fence(whole, rest_offset + at)) {
            return Some(Classified::new("result-then-next", "working", "idle", result.clone()).resulting(result));
        }
        return match approval_ask(whole, tail_start + start, linked_threads) {
            Some(ApprovalAsk::Stale) => None,
            Some(ApprovalAsk::Ask(needs)) => Some(Classified::new("result-approval-ask", "blocked", "blocked", result).needing(needs)),
            None => Some(Classified::new("result-marker", "done", "idle", result.clone()).resulting(result)),
        };
    }
    if let Some(marker) = &marker {
        if marker.state == "failed" {
            return Some(Classified { result: None, ..Classified::new("failed-marker", "failed", "idle", cap_units(&marker.capture, FIELD_UNITS)) });
        }
        let after = &rest[marker.end..];
        let paragraphs = split_by(&PARAGRAPHS, after).into_iter().filter(|part| !part.trim().is_empty()).count();
        if paragraphs >= 3 {
            return None;
        }
        if !NOTHING_NEEDED.is_match(rest) {
            let needs = cap_units(&marker.capture, FIELD_UNITS);
            return Some(Classified::new("blocked-marker", "blocked", "blocked", needs.clone()).needing(needs));
        }
        if let Some((_, _, capture)) = &result_line {
            let result = cap_units(capture, FIELD_UNITS);
            return Some(Classified::new("blocked-disclaimed", "done", "idle", result.clone()).resulting(result));
        }
        return None;
    }
    let question_end = tail.trim_end().ends_with(['?', '\u{ff1f}']);
    if question_end && tail.trim_end_matches(|c: char| c == '?' || c == '\u{ff1f}' || c.is_whitespace()).encode_utf16().count() >= 4 {
        let cut = [last_index(tail, "\n"), last_index(tail, ". "), last_index(tail, "! "), last_index_before(tail, "? ", tail.len().saturating_sub(2))]
            .into_iter()
            .max()
            .unwrap_or(-1);
        let at = if cut < 0 { 0 } else { cut as usize };
        if !in_fence(whole, tail_start + at) {
            let from = if cut < 0 { 0 } else { next_char(tail, cut as usize) };
            let needs = cap_units(tail[from..].trim(), FIELD_UNITS);
            if OFFER.is_match(&needs) {
                return None;
            }
            return Some(Classified::new("trailing-q", "blocked", "blocked", needs.clone()).needing(needs));
        }
    }
    let cut = [0, last_index(tail, ". "), last_index(tail, "! "), last_index(tail, "? "), last_index(tail, "\n")].into_iter().max().unwrap_or(0) as usize;
    let last = tail[cut..].trim_start_matches(|c: char| matches!(c, '.' | '!' | '?') || c.is_whitespace());
    let fenced = in_fence(whole, tail_start + cut);
    if let Some((start, end)) = WAIT_EXTERNAL.find_from(last, 0).filter(|_| !fenced) {
        return Some(Classified::new("wait-external", "working", "idle", cap_units(&last[start..end], FIELD_UNITS)));
    }
    let mut stale_ask = false;
    if !fenced {
        for (start, end) in asks_from(&USER_ASK, last, 0) {
            let near = around(last, start, end);
            match ask_kind(last, start, &last[start..end], &near) {
                AskKind::NotAnAsk => continue,
                AskKind::Defer => return None,
                AskKind::Ask => {}
            }
            if linked_threads && THREAD_LINK.is_match(near.after) || !ASK_SUBJECT.is_match(near.before) && AFTER_VERB.is_match(near.after) {
                stale_ask = true;
                continue;
            }
            let needs = cap_units(last[start..].trim(), FIELD_UNITS);
            return Some(Classified::new("awaiting-user", "blocked", "blocked", needs.clone()).needing(needs));
        }
    }
    if let Some((start, _)) = ASK_VERB.find_from(last, 0).filter(|_| !fenced) {
        let needs = cap_units(last[start..].trim(), FIELD_UNITS);
        return Some(Classified::new("ask-verb", "blocked", "blocked", needs.clone()).needing(needs));
    }
    if !fenced && AUTH_PROSE.is_match(last) {
        return Some(Classified::new("auth-prose", "blocked", "blocked", "authentication required".into()).needing(cap_units(last, FIELD_UNITS)));
    }
    let open = !fenced && !stale_ask;
    let detail = || cap_units(last, FIELD_UNITS);
    if open && WORKING_VERB.is_match(last) && !WORKING_LATER.is_match(last) {
        return Some(Classified::new("working-verb", "working", "active", detail()));
    }
    if open && AGENTS_STATUS.is_match(last) {
        return Some(Classified::new("agents-status", "working", "idle", detail()));
    }
    if open && CHECK_BACK.is_match(last) {
        return Some(Classified::new("will-check-back", "working", "idle", detail()));
    }
    if !fenced && CANT_PROCEED.is_match(last) {
        return Some(Classified::new("cant-proceed", "blocked", "blocked", detail()).needing(detail()));
    }
    if open && GIVING_UP.is_match(last) {
        return Some(Classified::new("giving-up", "failed", "idle", detail()));
    }
    if open && PUSHED.is_match(last) {
        return Some(Classified::new("pushed-committed", "done", "idle", detail()).resulting(detail()));
    }
    if open && READY_FOR.is_match(last) {
        return Some(Classified::new("ready-for", "done", "idle", detail()));
    }
    if open && VERDICT.is_match(last) {
        return Some(Classified::new("verdict-marker", "done", "idle", detail()).resulting(detail()));
    }
    if !fenced && PLEASE_DO.is_match(last) {
        return Some(Classified::new("please-do-x", "blocked", "blocked", detail()).needing(detail()));
    }
    if !fenced && STOPPING_HERE.is_match(last) {
        return Some(Classified::new("stopping-here", "blocked", "blocked", detail()).needing(detail()));
    }
    match approval_ask(whole, tail_start, linked_threads) {
        Some(ApprovalAsk::Ask(needs)) => Some(Classified::new("leading-approval-ask", "blocked", "blocked", needs.clone()).needing(needs)),
        _ => None,
    }
}

fn split_by<'a>(pattern: &Re, text: &'a str) -> Vec<&'a str> {
    let mut parts = Vec::new();
    let mut at = 0;
    for (start, end) in pattern.find_all(text) {
        parts.push(&text[at..start]);
        at = end;
    }
    parts.push(&text[at..]);
    parts
}

fn last_index(text: &str, needle: &str) -> isize {
    text.rfind(needle).map_or(-1, |at| at as isize)
}

fn last_index_before(text: &str, needle: &str, from: usize) -> isize {
    let limit = (from + needle.len()).min(text.len());
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].rfind(needle).map_or(-1, |at| at as isize)
}

pub fn heuristic(text: &str) -> Classified {
    let last = text.split('\n').map(str::trim).filter(|line| !line.is_empty()).last();
    Classified::new("heuristic", "working", "idle", last.map_or_else(|| "\u{2014}".into(), |line| cap_units(line, FIELD_UNITS)))
}

pub fn merge(reply: &Map<String, Value>, held: &str, pre: Option<&Classified>) -> Classified {
    let text = |key: &str| reply.get(key).and_then(Value::as_str).filter(|value| !value.is_empty());
    let state = text("state")
        .filter(|state| matches!(*state, "working" | "blocked" | "done" | "failed"))
        .map(str::to_string)
        .or_else(|| pre.map(|pre| pre.state.clone()))
        .unwrap_or_else(|| held.to_string());
    let tempo = if matches!(state.as_str(), "done" | "failed" | "stopped") {
        "idle".to_string()
    } else {
        text("tempo")
            .filter(|tempo| matches!(*tempo, "active" | "idle" | "blocked"))
            .map(str::to_string)
            .or_else(|| pre.map(|pre| pre.tempo.clone()))
            .unwrap_or_else(|| "active".into())
    };
    let result = match reply.get("output").filter(|output| !output.is_null()) {
        Some(output) => output.get("result").and_then(Value::as_str).filter(|result| !result.is_empty()).map(|result| cap_units(result, FIELD_UNITS)),
        None => pre.and_then(|pre| pre.result.clone()),
    };
    let needs = text("needs").map(str::to_string).or_else(|| if tempo == "blocked" { pre.and_then(|pre| pre.needs.clone()) } else { None });
    Classified {
        detail: text("detail").map(str::to_string).or_else(|| pre.map(|pre| pre.detail.clone())).unwrap_or_default(),
        state,
        tempo,
        needs,
        result,
        branch: pre.and_then(|pre| pre.branch),
    }
}

pub fn tool_summary(calls: &[&str]) -> String {
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for name in calls {
        match counts.iter_mut().find(|(known, _)| known == name) {
            Some((_, count)) => *count += 1,
            None => counts.push((name, 1)),
        }
    }
    counts.sort_by(|a, b| b.1.cmp(&a.1));
    counts
        .into_iter()
        .take(5)
        .map(|(name, count)| if count > 1 { format!("{name}\u{d7}{count}") } else { name.to_string() })
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn classifier_input(tail: &str, held: &str, latest_ask: Option<&str>, tools: &str, minutes: u64) -> String {
    let ask = latest_ask.map(|ask| format!("\nUser's most recent ask: \"{ask}\"")).unwrap_or_default();
    let tools = if tools.is_empty() { "none" } else { tools };
    format!(
        "Current state: {held} (for {minutes}m)\nTool calls so far: {tools}{ask}\n\nAssistant message tail (last {} chars):\n{tail}",
        tail.encode_utf16().count()
    )
}

pub fn classifier_tail(text: &str) -> &str {
    &text[units_back(text, text.len(), CLASSIFIER_TAIL_UNITS)..]
}

pub fn api_error_state(kind: Option<&str>, message: &str, cause: Option<&str>) -> Option<(&'static str, &'static str)> {
    let blocked = |needs| Some(("blocked", needs));
    match cause {
        Some("dlp_request_denied" | "safety_monitor_blocked") => return Some(("failed", "API error")),
        Some("oauth_refresh_store_refused") => return blocked("login can't be saved \u{2014} see detail"),
        Some("stored_login_refused" | "named_profile_unusable") => return blocked("sign-in not available \u{2014} see detail"),
        Some("network_edge_blocked") => return blocked("network or region blocked \u{2014} check VPN or network"),
        Some("login_replaces_organization_sign_in") => return blocked("no usable credential \u{2014} see detail"),
        _ => {}
    }
    match kind {
        Some("authentication_failed") => blocked("login required \u{2014} run /login"),
        Some("oauth_org_not_allowed") => blocked(match message {
            CONSOLE_SIGN_IN_NOT_CONSOLE => "can't use Anthropic Console sign-in \u{2014} run /login or use API key",
            CONSOLE_SIGN_IN_ASK_ADMIN => "can't use Anthropic Console sign-in \u{2014} run /login",
            SUBSCRIPTION_PAST_DUE => "can't use subscription \u{2014} pay or renew, or use API key",
            _ => "org disabled OAuth \u{2014} use API key or ask admin",
        }),
        Some("account_on_hold") => blocked("account on hold \u{2014} see detail"),
        Some("cloud_credential_error") => blocked("cloud credentials unavailable \u{2014} check or refresh them"),
        Some("verification_required") => blocked("organization verification required \u{2014} see detail"),
        Some("billing_error") => blocked("usage limit reached \u{2014} check plan"),
        Some("rate_limit") => blocked("rate limited \u{2014} wait and retry"),
        Some("overloaded") => blocked("API overloaded \u{2014} wait and retry"),
        Some("server_error") => blocked("API unavailable \u{2014} retry"),
        Some("invalid_request") => {
            static TOO_LARGE: LazyLock<Re> = LazyLock::new(|| re(r"\b(too long|too large|exceeds|token limit|prompt is too long)\b", "i"));
            blocked(if TOO_LARGE.is_match(message) { "request too large \u{2014} /compact or trim" } else { "invalid API request \u{2014} see detail" })
        }
        Some("max_output_tokens") => None,
        None => blocked("API error \u{2014} see detail"),
        Some(_) => Some(("failed", "API error")),
    }
}

pub fn api_error_patch(kind: Option<&str>, message: &str, cause: Option<&str>) -> Option<Value> {
    let (state, needs) = api_error_state(kind, message, cause)?;
    static PLEASE_LOGIN: LazyLock<Re> = LazyLock::new(|| re(r"^Please run \/login \u00B7 ", ""));
    static FAILED_AUTH: LazyLock<Re> = LazyLock::new(|| re(r"^Failed to authenticate\. ", ""));
    static TRAILING_LOGIN: LazyLock<Re> = LazyLock::new(|| re(r" \u00B7 Please run \/login(?= \u00B7 |$)", ""));
    let mut text = replace_first(&PLEASE_LOGIN, message);
    text = replace_first(&FAILED_AUTH, &text);
    text = replace_first(&TRAILING_LOGIN, &text);
    if text == "Not logged in" {
        text.clear();
    }
    let detail = truncate_width(&crate::redact_secrets::redact_str(&text.split_whitespace().collect::<Vec<_>>().join(" ")), FIELD_UNITS);
    let failed = state == "failed";
    let needs = (!failed).then(|| if detail.is_empty() { needs.to_string() } else { format!("{needs} \u{b7} {detail}") });
    Some(json!({
        "state": state,
        "detail": detail,
        "tempo": if failed { "idle" } else { "blocked" },
        "needs": needs,
        "block": Value::Null,
        "output": Value::Null,
    }))
}

fn replace_first(pattern: &Re, text: &str) -> String {
    match pattern.find_from(text, 0) {
        Some((start, end)) => format!("{}{}", &text[..start], &text[end..]),
        None => text.to_string(),
    }
}

static TURN_API_ERROR: std::sync::Mutex<Option<(Option<String>, Option<String>)>> = std::sync::Mutex::new(None);

pub fn note_turn_api_error(kind: Option<&str>, cause: Option<&str>) {
    if let Ok(mut slot) = TURN_API_ERROR.lock() {
        *slot = Some((kind.map(str::to_string), cause.map(str::to_string)));
    }
}

pub fn take_turn_api_error() -> Option<(Option<String>, Option<String>)> {
    TURN_API_ERROR.lock().ok().and_then(|mut slot| slot.take())
}

pub fn api_status_label(status: Option<u16>) -> &'static str {
    match status {
        Some(429) => "Rate limited",
        Some(529) => "API overloaded",
        Some(401 | 403) => "Authentication failed",
        _ => "API error",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiWait {
    Retry { since: i64, attempt: u32, status: Option<u16>, next_try_at: i64 },
    Compacting { since: i64 },
}

pub enum WaitEvent {
    ApiError { attempt: u32, status: Option<u16>, retry_in_ms: i64 },
    Status(Option<String>),
    Streaming,
    Reply,
    Other,
}

const RETRY_JITTER_MS: i64 = 5000;
const WAIT_SHOWN_MS: i64 = 60_000;

pub fn next_wait(wait: Option<ApiWait>, event: &WaitEvent, now: i64) -> Option<ApiWait> {
    match event {
        WaitEvent::ApiError { attempt, status, retry_in_ms } => {
            let next_try_at = now + retry_in_ms;
            if let Some(ApiWait::Retry { attempt: held, status: held_status, next_try_at: held_at, .. }) = &wait {
                if held == attempt && held_status == status && (held_at - next_try_at).abs() < RETRY_JITTER_MS {
                    return wait;
                }
            }
            let since = match wait {
                Some(ApiWait::Retry { since, .. }) => since,
                _ => now,
            };
            Some(ApiWait::Retry { since, attempt: *attempt, status: *status, next_try_at })
        }
        WaitEvent::Status(Some(status)) if status == "compacting" => match wait {
            Some(ApiWait::Compacting { .. }) => wait,
            _ => Some(ApiWait::Compacting { since: now }),
        },
        WaitEvent::Status(None) if matches!(wait, Some(ApiWait::Compacting { .. })) => None,
        WaitEvent::Streaming | WaitEvent::Reply => None,
        _ => wait,
    }
}

pub fn wait_note(wait: Option<&ApiWait>, running: bool, now: i64, enabled: bool) -> Option<String> {
    let wait = wait?;
    let since = match wait {
        ApiWait::Retry { since, .. } | ApiWait::Compacting { since } => *since,
    };
    if !running || now - since < WAIT_SHOWN_MS || !enabled {
        return None;
    }
    let span = |ms: i64| crate::goal::most_significant(u64::try_from(ms.max(0)).unwrap_or(0));
    let waited = span(now - since);
    let ApiWait::Retry { attempt, status, next_try_at, .. } = wait else {
        return Some(format!("compacting its conversation for {waited}"));
    };
    let until = next_try_at - now;
    if -until >= WAIT_SHOWN_MS {
        return Some(format!(
            "API requests failing for {waited} ({}); the retry was due {} ago",
            api_status_label(*status),
            span(-until)
        ));
    }
    let next = if until > 0 { format!(", next try in {}", span(until)) } else { String::new() };
    Some(format!("retrying its API request for {waited} ({}, attempt {attempt}{next})", api_status_label(*status)))
}

pub const USAGE_LIMIT: &str = "usage limit";

pub fn resets_phrase(formatted: Option<&str>) -> Option<String> {
    let formatted = formatted?;
    Some(if formatted.starts_with(|c: char| c.is_ascii_digit()) { format!("resets at {formatted}") } else { format!("resets {formatted}") })
}

pub fn paused_reason(reset: Option<&str>, held_for_login: bool) -> String {
    if held_for_login {
        return "login changed \u{b7} send a prompt to continue".into();
    }
    resets_phrase(reset).map_or_else(|| USAGE_LIMIT.to_string(), |phrase| format!("{USAGE_LIMIT} {phrase}"))
}

pub fn paused_line(reset: Option<&str>, held_for_login: bool) -> String {
    format!("Paused \u{b7} {}", paused_reason(reset, held_for_login))
}

pub fn paused_summary(reset_long: Option<&str>, held_for_login: bool) -> String {
    if held_for_login {
        return "Paused \u{b7} login changed \u{b7} continue it from the terminal".into();
    }
    let phrase = resets_phrase(reset_long).unwrap_or_else(|| "resets".into());
    format!("Paused \u{b7} continues after the {USAGE_LIMIT} {phrase}")
}

pub fn paused_statuses(reset: Option<&str>, held_for_login: bool) -> [Vec<String>; 3] {
    [
        vec!["paused".into(), paused_reason(reset, held_for_login)],
        vec!["paused".into(), if held_for_login { "login changed".into() } else { USAGE_LIMIT.into() }],
        vec!["paused".into()],
    ]
}

pub const CLOUD_GLYPH: &str = "\u{25c7}";
pub const READY_GLYPH: &str = "\u{25c6}";

#[derive(Debug, Clone, Default)]
pub struct PillTask<'a> {
    pub kind: &'a str,
    pub monitor: bool,
    pub team: Option<&'a str>,
    pub ultraplan: Option<Option<&'a str>>,
    pub remote_workflow: bool,
    pub artifact_monitor: bool,
    pub open_question: bool,
}

use crate::util::counted_s as plural;

pub fn background_tasks(count: usize) -> String {
    format!("{count} background {}", if count == 1 { "task" } else { "tasks" })
}

pub fn background_workflows(count: usize) -> String {
    if count == 1 { "1 background dynamic workflow".into() } else { format!("{count} background dynamic workflows") }
}

pub fn pill(tasks: &[PillTask<'_>]) -> Option<String> {
    let first = tasks.first()?;
    let count = tasks.len();
    if tasks.iter().all(|task| task.kind == first.kind) {
        match first.kind {
            "local_bash" => {
                let monitors = tasks.iter().filter(|task| task.monitor).count();
                let shells = count - monitors;
                let mut parts = Vec::new();
                if shells > 0 {
                    parts.push(plural(shells, "shell"));
                }
                if monitors > 0 {
                    parts.push(plural(monitors, "monitor"));
                }
                return Some(parts.join(", "));
            }
            "in_process_teammate" => {
                let teams: HashSet<&str> = tasks.iter().map(|task| task.team.unwrap_or("")).collect();
                return Some(plural(teams.len(), "team"));
            }
            "local_agent" => return Some(if count == 1 { "1 background agent".into() } else { format!("{count} background agents") }),
            "remote_agent" => {
                if count == 1 {
                    if let Some(phase) = first.ultraplan {
                        return Some(match phase {
                            Some("plan_ready") => format!("{READY_GLYPH} ultraplan ready"),
                            Some("needs_input") => format!("{CLOUD_GLYPH} ultraplan needs your input"),
                            _ => format!("{CLOUD_GLYPH} ultraplan"),
                        });
                    }
                }
                if tasks.iter().all(|task| task.remote_workflow) {
                    return Some(if count == 1 { format!("{CLOUD_GLYPH} 1 cloud dynamic workflow") } else { format!("{CLOUD_GLYPH} {count} cloud dynamic workflows") });
                }
                return Some(if count == 1 { format!("{CLOUD_GLYPH} 1 cloud session") } else { format!("{CLOUD_GLYPH} {count} cloud sessions") });
            }
            "local_workflow" => return Some(background_workflows(count)),
            "monitor_mcp" | "monitor_ws" => {
                if tasks.iter().all(|task| task.artifact_monitor) {
                    return Some(if count == 1 { "1 Artifact comment monitor".into() } else { format!("{count} Artifact comment monitors") });
                }
                return Some(plural(count, "monitor"));
            }
            "mcp_task" => return Some(if count == 1 { "1 MCP task".into() } else { format!("{count} MCP tasks") }),
            "dream" => return Some("dreaming".into()),
            "auto_mode_scan" => return Some("auto-mode scan".into()),
            "post_turn_memory" => return Some("saving memories".into()),
            _ => {}
        }
    }
    Some(background_tasks(count))
}

pub fn pill_with(local: &[PillTask<'_>], remote_kinds: &[&str], scheduled: usize) -> Option<String> {
    if remote_kinds.len() + scheduled == 0 {
        return pill(local);
    }
    let total = local.len() + remote_kinds.len() + scheduled;
    if total == scheduled {
        return Some(format!("{total} scheduled {}", if total == 1 { "task" } else { "tasks" }));
    }
    let workflows = scheduled == 0 && remote_kinds.iter().all(|kind| *kind == "local_workflow") && local.iter().all(|task| task.kind == "local_workflow");
    Some(if workflows { background_workflows(total) } else { background_tasks(total) })
}

pub fn exit_summary(local: &[PillTask<'_>], crons: usize) -> String {
    [pill(local).unwrap_or_default(), if crons > 0 { plural(crons, "loop") } else { String::new() }]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn detach_message(tasks_in_flight: usize) -> Option<String> {
    (tasks_in_flight > 0).then(|| format!("Detached. {} still running. Run `claude agents` to see your background sessions.", plural(tasks_in_flight, "task")))
}

const SUMMARY_DETAIL_WIDTH: usize = 50;

pub fn summary_row(label: &str, description: &str) -> (String, String) {
    (label.to_string(), first_line_width(&crate::redact_secrets::redact_str(description), SUMMARY_DETAIL_WIDTH))
}

pub fn completed_group_notification(bash: bool, count: usize) -> String {
    let summary = if bash { format!("{count} background commands completed") } else { format!("{count} remote tasks completed") };
    format!("<task-notification><status>completed</status><summary>{summary}</summary></task-notification>")
}

pub const BACKGROUND_COMMAND_PREFIX: &str = "Background command ";
pub const REMOTE_TASK_PREFIX: &str = "Remote task \"";

pub fn started_in_background(description: &str) -> String {
    format!("Started in the background: {description}")
}

pub fn still_backgrounding_restartable(count: usize) -> String {
    format!(
        "Still backgrounding after the current tool \u{2014} waiting for {count} running {} so the work carries over. Press \u{2190} again to skip ahead and restart {} from the beginning.",
        if count == 1 { "subagent" } else { "subagents" },
        if count == 1 { "it" } else { "them" }
    )
}

pub fn backgrounding_cancelled(reason: &str, hint: Option<&str>) -> String {
    format!("Backgrounding cancelled \u{2014} {reason}.{}", hint.map(|hint| format!(" {hint}")).unwrap_or_default())
}

pub fn artifact_monitors_started(count: usize) -> String {
    format!(
        "Backgrounding cancelled \u{2014} {count} Artifact comment {} started after you pressed \u{2190}. Press \u{2190} again to review and confirm.",
        if count == 1 { "monitor" } else { "monitors" }
    )
}

pub const FOREGROUND_TASK_RUNNING: &str = "Cannot open agents \u{2014} a task is running in the foreground.";

pub const STARTING_PREVIEW_FOOTER: &str = "  Session is starting, showing its transcript until then \u{b7} Ctrl+Z to detach";
pub const SESSION_STARTING: &str = "Session is starting \u{b7} Ctrl+Z to detach";
pub const WAITING_FOR_REDRAW: &str = "Waiting for session to redraw\u{2026} Ctrl+Z to detach";
pub const KEEPS_STALLING: &str = "Session keeps stalling at startup.";
pub const NOT_RESPONDING_RESTARTING: &str = "Session not responding \u{2014} restarting it\u{2026}";
pub const OPENED_ELSEWHERE: &str = "Session opened in another window";

pub const ATTACH_STALL_MS: u64 = 5000;
pub const ATTACH_STALL_WRAPPED_MS: u64 = 12_000;
pub const ATTACH_TICK: Duration = Duration::from_millis(1000);
pub const ATTACH_FIRST_PAINT: Duration = Duration::from_millis(500);

pub fn attach_stall_ms(flag: Option<u64>, launcher_configured: bool) -> u64 {
    let configured = flag.unwrap_or(ATTACH_STALL_MS);
    if configured == 0 {
        return 0;
    }
    configured.max(if launcher_configured { ATTACH_STALL_WRAPPED_MS } else { 2000 })
}

pub fn stall_ticks(stall_ms: u64) -> u64 {
    if stall_ms == 0 { 0 } else { 1.max((stall_ms.saturating_sub(500) + 999) / 1000) }
}

pub fn waiting_line(record_state: &str) -> &'static str {
    if matches!(record_state, "starting" | "resuming" | "adopted" | "crashed") { SESSION_STARTING } else { WAITING_FOR_REDRAW }
}

pub fn dim_notice(text: &str) -> String {
    format!("\n  \x1b[2m{text}\x1b[0m\n")
}

pub fn exec_outcome_line(outcome: Option<&str>) -> String {
    let word = match outcome {
        Some("done") => "done",
        Some("killed") => "stopped",
        _ => "failed",
    };
    format!("\r\n\x1b[2m\u{2014} {word} \u{b7} Ctrl+Z to return \u{2014}\x1b[0m\r\n")
}

pub fn keeps_stalling_detail(short: &str, log_hint: &str) -> String {
    format!("Session {short} keeps stalling at startup \u{2014} check {log_hint} for logs.")
}

pub fn coded_error(code: &str, tab: Option<&str>, message: &str) -> String {
    static TAB: LazyLock<Re> = LazyLock::new(|| re(r"^[A-Za-z0-9._-]{1,64}$", ""));
    match tab.filter(|tab| TAB.is_match(tab)) {
        Some(tab) => format!("{code}:{tab}: {message}"),
        None => format!("{code}: {message}"),
    }
}

pub fn service_starting(service: &str) -> String {
    format!("{service} starting (adoption in progress)")
}

pub fn proto_mismatch(server: u32, client: i64, service: &str) -> String {
    format!("proto mismatch (server={server}, client={client}) \u{2014} {service} and CLI versions differ; restart claude")
}

pub fn npm_update_wait(minutes: u64, cause: &str) -> String {
    format!("Claude Code is being updated by npm on this machine (still not runnable after {minutes} min, {cause}) \u{2014} try again when the update finishes")
}

pub const SUBAGENT_STATUS_FIRST: Duration = Duration::from_millis(300);
pub const SUBAGENT_STATUS_INTERVAL: Duration = Duration::from_millis(5000);
pub const SUBAGENT_STATUS_TIMEOUT: Duration = Duration::from_millis(5000);

pub struct SubagentRow<'a> {
    pub id: &'a str,
    pub name: Option<&'a str>,
    pub kind: &'a str,
    pub agent_type: Option<&'a str>,
    pub status: &'a str,
    pub description: &'a str,
    pub label: Option<&'a str>,
    pub start_time: i64,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    pub context_window_size: Option<u64>,
    pub token_count: u64,
    pub token_samples: &'a [u64],
    pub cwd: &'a str,
}

pub fn subagent_status_input(mut base: Map<String, Value>, columns: usize, rows: &[SubagentRow<'_>]) -> Value {
    base.insert("columns".into(), json!(columns));
    let tasks: Vec<Value> = rows
        .iter()
        .map(|row| {
            let mut task = Map::new();
            task.insert("id".into(), json!(row.id));
            if let Some(name) = row.name {
                task.insert("name".into(), json!(name));
            }
            task.insert("type".into(), json!(row.kind));
            if let Some(agent_type) = row.agent_type {
                task.insert("agentType".into(), json!(agent_type));
            }
            task.insert("status".into(), json!(row.status));
            task.insert("description".into(), json!(row.description));
            task.insert("label".into(), json!(row.label.filter(|label| !label.is_empty()).unwrap_or(row.description)));
            task.insert("startTime".into(), json!(row.start_time));
            if let Some(model) = row.model {
                task.insert("model".into(), json!(model));
            }
            if let Some(effort) = row.effort {
                task.insert("effort".into(), json!(effort));
            }
            if let Some(size) = row.context_window_size {
                task.insert("contextWindowSize".into(), json!(size));
            }
            task.insert("tokenCount".into(), json!(row.token_count));
            task.insert("tokenSamples".into(), json!(row.token_samples));
            task.insert("cwd".into(), json!(row.cwd));
            Value::Object(task)
        })
        .collect();
    base.insert("tasks".into(), Value::Array(tasks));
    Value::Object(base)
}

pub fn parse_subagent_status(stdout: &str, mut log: impl FnMut(String)) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for line in stdout.split('\n') {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            log(format!("subagentStatusLine emitted non-JSON line: {line}"));
            continue;
        };
        match (value.get("id").and_then(Value::as_str), value.get("content").and_then(Value::as_str)) {
            (Some(id), Some(content)) if value.is_object() => {
                out.insert(id.to_string(), content.to_string());
            }
            _ => log("subagentStatusLine emitted invalid schema: expected {id: string, content: string}".into()),
        }
    }
    out
}

pub const SUBAGENT_STATUS_UNTRUSTED: &str = "Skipping subagentStatusLine execution - workspace trust not accepted";
pub const SUBAGENT_STATUS_NO_PLUGIN_VARS: &str = "Skipping subagentStatusLine execution - the plugin variables it needs aren't available: they are set only for the command a plugin's own settings.json supplies, once that plugin's data dir exists";

pub fn run_subagent_status(command: &str, cwd: &std::path::Path, env: &HashMap<String, String>, input: &Value, mut log: impl FnMut(String)) -> Option<BTreeMap<String, String>> {
    use std::io::Write;
    use std::process::Stdio;
    let mut env = env.clone();
    let mut shell = crate::platform::shell::display_command_shell(command, &mut env)?;
    let mut child = shell
        .current_dir(cwd)
        .env_clear()
        .envs(&env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.to_string().as_bytes());
    }
    let deadline = std::time::Instant::now() + SUBAGENT_STATUS_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                log("subagentStatusLine exited 1: timed out".into());
                return None;
            }
        }
    }
    let output = child.wait_with_output().ok()?;
    if !output.status.success() {
        log(format!("subagentStatusLine exited {}: {}", output.status.code().unwrap_or(1), String::from_utf8_lossy(&output.stderr)));
        return None;
    }
    Some(parse_subagent_status(&String::from_utf8_lossy(&output.stdout), log))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(text: &str) -> Option<(String, String, Option<&'static str>)> {
        preclassify(text, false).map(|c| (c.state, c.tempo, c.branch))
    }

    #[test]
    fn result_lines_finish_a_session() {
        let done = preclassify("Did the work.\nresult: shipped the parser", false).unwrap();
        assert_eq!((done.state.as_str(), done.branch), ("done", Some("result-marker")));
        assert_eq!(done.result.as_deref(), Some("shipped the parser"));
        let next = preclassify("result: half done\nnext: wire it up", false).unwrap();
        assert_eq!((next.state.as_str(), next.tempo.as_str()), ("working", "idle"));
        assert_eq!(state("```\nresult: inside a fence\n```").map(|s| s.2), None);
    }

    #[test]
    fn markers_and_questions_block() {
        let blocked = preclassify("Tried it.\nneeds input: which branch?", false).unwrap();
        assert_eq!((blocked.state.as_str(), blocked.needs.as_deref()), ("blocked", Some("which branch?")));
        assert_eq!(state("Tests broke.\nfailed: the build cannot run").unwrap().0, "failed");
        let question = preclassify("I looked at both. Which one should I keep?", false).unwrap();
        assert_eq!(question.needs.as_deref(), Some("Which one should I keep?"));
        assert_eq!(state("Done. Want me to also add tests?"), None);
    }

    #[test]
    fn closing_sentences_read_by_shape() {
        assert_eq!(state("Let me run the tests now").map(|s| s.2), Some(Some("working-verb")));
        assert_eq!(state("Pushed to `main`").map(|s| s.0), Some("done".into()));
        assert_eq!(state("Waiting for the CI to finish").map(|s| s.2), Some(Some("wait-external")));
        assert_eq!(state("All set. Awaiting your approval.").map(|s| s.2), Some(Some("awaiting-user")));
        assert_eq!(state("This is not awaiting your approval.").map(|s| s.2), None);
        assert_eq!(state("Please run `make` and tell me").map(|s| s.2), Some(Some("ask-verb")));
        assert_eq!(state("hello there"), None);
    }

    #[test]
    fn heuristic_and_merge_follow_the_reference() {
        assert_eq!(heuristic("a\n  last  \n").detail, "last");
        assert_eq!(heuristic("").detail, "\u{2014}");
        let reply: Map<String, Value> = serde_json::from_str(r#"{"state":"done","tempo":"active","detail":"ok","output":{"result":"r"}}"#).unwrap();
        let merged = merge(&reply, "working", None);
        assert_eq!((merged.state.as_str(), merged.tempo.as_str(), merged.result.as_deref()), ("done", "idle", Some("r")));
        let unknown: Map<String, Value> = serde_json::from_str(r#"{"state":"weird"}"#).unwrap();
        assert_eq!(merge(&unknown, "blocked", None).state, "blocked");
        assert_eq!(cap_units(&"x".repeat(900), FIELD_UNITS).encode_utf16().count(), 800);
        assert_eq!(tool_summary(&["Read", "Bash", "Read"]), "Read\u{d7}2, Bash");
    }

    #[test]
    fn api_errors_name_what_is_needed() {
        assert_eq!(api_error_state(Some("overloaded"), "", None), Some(("blocked", "API overloaded \u{2014} wait and retry")));
        assert_eq!(api_error_state(Some("invalid_request"), "prompt is too long", None).unwrap().1, "request too large \u{2014} /compact or trim");
        assert_eq!(api_error_state(Some("oauth_org_not_allowed"), SUBSCRIPTION_PAST_DUE, None).unwrap().1, "can't use subscription \u{2014} pay or renew, or use API key");
        assert_eq!(api_error_state(Some("max_output_tokens"), "", None), None);
        assert_eq!(api_error_state(Some("mystery"), "", None), Some(("failed", "API error")));
        let patch = api_error_patch(Some("authentication_failed"), "Not logged in", None).unwrap();
        assert_eq!(patch["needs"], "login required \u{2014} run /login");
        assert_eq!(patch["detail"], "");
    }

    #[test]
    fn waits_read_like_the_row_notes() {
        let wait = next_wait(None, &WaitEvent::ApiError { attempt: 2, status: Some(529), retry_in_ms: 30_000 }, 0);
        assert_eq!(wait_note(wait.as_ref(), true, 90_000, true), None.or(Some("API requests failing for 1m (API overloaded); the retry was due 1m ago".into())));
        assert_eq!(wait_note(wait.as_ref(), true, 61_000, true), Some("retrying its API request for 1m (API overloaded, attempt 2)".into()));
        assert_eq!(wait_note(wait.as_ref(), true, 61_000, false), None);
        let compacting = next_wait(None, &WaitEvent::Status(Some("compacting".into())), 0);
        assert_eq!(wait_note(compacting.as_ref(), true, 120_000, true), Some("compacting its conversation for 2m".into()));
        assert_eq!(next_wait(compacting, &WaitEvent::Reply, 1), None);
    }

    #[test]
    fn paused_rows() {
        assert_eq!(paused_line(Some("3pm"), false), "Paused \u{b7} usage limit resets at 3pm");
        assert_eq!(paused_line(Some("3:00pm"), false), "Paused \u{b7} usage limit resets at 3:00pm");
        assert_eq!(paused_line(Some("3:00pm".trim_start_matches('3')), false), "Paused \u{b7} usage limit resets :00pm");
        assert_eq!(paused_line(None, true), "Paused \u{b7} login changed \u{b7} send a prompt to continue");
        assert_eq!(paused_summary(None, false), "Paused \u{b7} continues after the usage limit resets");
        assert_eq!(paused_summary(Some("9am"), false), "Paused \u{b7} continues after the usage limit resets at 9am");
        assert_eq!(paused_summary(Some("tomorrow 9am"), false), "Paused \u{b7} continues after the usage limit resets tomorrow 9am");
        assert_eq!(resets_phrase(Some("9am")).as_deref(), Some("resets at 9am"));
        assert_eq!(paused_statuses(None, true)[1], vec!["paused".to_string(), "login changed".into()]);
    }

    #[test]
    fn pills_name_every_kind() {
        let shell = PillTask { kind: "local_bash", ..Default::default() };
        let monitor = PillTask { kind: "local_bash", monitor: true, ..Default::default() };
        assert_eq!(pill(&[shell.clone(), monitor.clone(), monitor.clone()]).as_deref(), Some("1 shell, 2 monitors"));
        let agent = PillTask { kind: "local_agent", ..Default::default() };
        assert_eq!(pill(&[agent.clone()]).as_deref(), Some("1 background agent"));
        assert_eq!(pill(&[agent.clone(), shell.clone()]).as_deref(), Some("2 background tasks"));
        let ready = PillTask { kind: "remote_agent", ultraplan: Some(Some("plan_ready")), ..Default::default() };
        assert_eq!(pill(&[ready]).as_deref(), Some("\u{25c6} ultraplan ready"));
        assert_eq!(pill(&[PillTask { kind: "dream", ..Default::default() }]).as_deref(), Some("dreaming"));
        assert_eq!(pill_with(&[], &[], 2).as_deref(), Some("2 scheduled tasks"));
        assert_eq!(exit_summary(&[agent], 1), "1 background agent, 1 loop");
        assert_eq!(detach_message(2).as_deref(), Some("Detached. 2 tasks still running. Run `claude agents` to see your background sessions."));
        assert_eq!(detach_message(0), None);
    }

    #[test]
    fn notices_and_attach_lines() {
        assert_eq!(still_backgrounding_restartable(1), "Still backgrounding after the current tool \u{2014} waiting for 1 running subagent so the work carries over. Press \u{2190} again to skip ahead and restart it from the beginning.");
        assert_eq!(backgrounding_cancelled("the turn was stopped", None), "Backgrounding cancelled \u{2014} the turn was stopped.");
        assert_eq!(completed_group_notification(true, 3), "<task-notification><status>completed</status><summary>3 background commands completed</summary></task-notification>");
        assert_eq!(waiting_line("starting"), SESSION_STARTING);
        assert_eq!(waiting_line("running"), WAITING_FOR_REDRAW);
        assert_eq!(attach_stall_ms(None, false), 5000);
        assert_eq!(attach_stall_ms(None, true), 12_000);
        assert_eq!(attach_stall_ms(Some(0), true), 0);
        assert_eq!(stall_ticks(5000), 5);
        assert_eq!(coded_error("ESTALLED", Some("tab-1"), "x"), "ESTALLED:tab-1: x");
        assert_eq!(coded_error("ESTALLED", None, "x"), "ESTALLED: x");
    }

    #[test]
    fn subagent_status_lines_parse_per_row() {
        let mut logged = Vec::new();
        let parsed = parse_subagent_status("{\"id\":\"a\",\"content\":\"hi\"}\nnope\n{\"id\":1}\n\n", |line| logged.push(line));
        assert_eq!(parsed.get("a").map(String::as_str), Some("hi"));
        assert_eq!(logged.len(), 2);
        let input = subagent_status_input(Map::new(), 80, &[SubagentRow {
            id: "a", name: None, kind: "local_agent", agent_type: Some("general-purpose"), status: "running", description: "d",
            label: None, start_time: 1, model: None, effort: None, context_window_size: None, token_count: 0, token_samples: &[], cwd: "/w",
        }]);
        assert_eq!(input["tasks"][0]["label"], "d");
        assert_eq!(input["columns"], 80);
    }
}
