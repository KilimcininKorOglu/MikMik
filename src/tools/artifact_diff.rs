use std::collections::HashSet;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::Regex;

use crate::jsdiff::{Hunk, Limits};
use crate::subagent_sanitize::{has_interrupt_note, hide_envelopes, hide_harness_markup, Hide, ARTIFACT_TAGS};

const CONTEXT: usize = 2;
const MAX_EDIT_LENGTH: usize = 1500;
const DIFF_TIMEOUT: Duration = Duration::from_millis(2000);
const PROBE_BUDGET: i64 = 96_000_000;
const PROBE_WALL: Duration = Duration::from_millis(2000);
const LOOKALIKE_COST: usize = 48;
const MAX_LINES: usize = 1_000_000;
const MAX_NAMED: usize = 4;
const JOIN: char = '\u{1f}';

pub(super) enum Compared {
    Identical,
    Diff { body: String, hunks: usize, live_only: usize, sent_only: usize },
    Unshowable(&'static str),
}

pub(super) fn comparable(page: &str) -> Option<String> {
    let unwrapped = super::artifact_page::unwrap_page(page).ok()?;
    let text = super::artifact_page::doc_anchor_ids(&unwrapped).replace("\r\n", "\n");
    Some(format!("{}\n", text.trim_end_matches('\n')))
}

pub(super) fn compare(sent: &str, live: &str, max_line_chars: usize) -> Compared {
    use Compared::Unshowable;
    let (Some(sent), Some(live)) = (comparable(sent), comparable(live)) else {
        return Unshowable("strip_unsettled");
    };
    if sent == live {
        return Compared::Identical;
    }
    let both = |test: &dyn Fn(&str) -> bool| test(&sent) || test(&live);
    if both(&super::artifact_frame::has_control_bytes) {
        return Unshowable("control_bytes");
    }
    if both(&has_interrupt_note) {
        return Unshowable("interrupt_literal");
    }
    if both(&|text: &str| text.contains(['\r', '\u{2028}', '\u{2029}'])) {
        return Unshowable("line_breaks");
    }
    if both(&combining_lead) {
        return Unshowable("combining_lead");
    }
    if both(&|text: &str| text.matches('\n').count() + 1 > MAX_LINES) {
        return Unshowable("probe_budget");
    }
    let limits = Limits { max_edit_length: Some(MAX_EDIT_LENGTH), timeout: Some(DIFF_TIMEOUT) };
    let Some(hunks) = crate::jsdiff::structured_patch(&sent, &live, CONTEXT, limits) else {
        return Unshowable("edit_budget");
    };
    if hunks.is_empty() {
        return Unshowable("empty");
    }
    let mut budget = Budget { left: PROBE_BUDGET, spent: false, deadline: Instant::now() + PROBE_WALL };
    let split = |budget: &Budget| Unshowable(if budget.spent { "probe_budget" } else { "envelope_split" });
    if tag_opened_before_hunk(&sent, &hunks, &mut budget) {
        return split(&budget);
    }

    let live_lines: Vec<&str> = live.split('\n').collect();
    let mut shown: Vec<String> = Vec::new();
    let mut named: Vec<(usize, String)> = Vec::new();
    let mut rows: Vec<Row> = Vec::new();
    let mut held = 0;
    let (mut live_only, mut sent_only) = (0, 0);
    for hunk in &hunks {
        shown.push(format!("@@ -{},{} +{},{} @@", hunk.old_start, hunk.old_lines, hunk.new_start, hunk.new_lines));
        let first = hunk.new_start.saturating_sub(1);
        rows.extend(live_lines.iter().take(first).skip(held).map(|text| Row { text: text.to_string(), marker: 'h', named: false }));
        held = first + hunk.new_lines;
        for line in &hunk.lines {
            let marker = line.chars().next().unwrap_or(' ');
            let text = &line[1..];
            let length = units(text);
            let long = length > max_line_chars;
            if marker != ' ' && long {
                return Unshowable("overlong_line");
            }
            if tail_opens_tag(text, &mut budget) || head_rewrites(text, &mut budget) {
                return split(&budget);
            }
            rows.push(Row { text: text.to_string(), marker, named: long });
            if long {
                named.push((shown.len(), format!("~ [an unchanged line of {} characters, identical in both, not shown]", super::artifact_handover::grouped(length))));
                shown.push(String::new());
                continue;
            }
            match marker {
                '+' => live_only += 1,
                '-' => sent_only += 1,
                _ => {}
            }
            shown.push(line.clone());
        }
    }
    rows.extend(live_lines.iter().skip(held).map(|text| Row { text: text.to_string(), marker: 'h', named: false }));
    let without = |dropped: char| rows.iter().filter(|row| row.marker != dropped).collect::<Vec<_>>();
    if forms_tag(&rows.iter().collect::<Vec<_>>(), &mut budget)
        || sent_only > 0 && forms_tag(&without('-'), &mut budget)
        || live_only > 0 && forms_tag(&without('+'), &mut budget)
    {
        return split(&budget);
    }
    let joined = shown.join("\n");
    if page_hidden(&joined) != joined {
        return Unshowable("envelope_markup");
    }
    let bare = shown.iter().map(|line| if line.starts_with("@@") { line.as_str() } else { line.get(1..).unwrap_or("") }).collect::<Vec<_>>().join("\n");
    if hide_harness_markup(&bare) != bare {
        return Unshowable("harness_markup");
    }
    for (at, text) in named {
        shown[at] = text;
    }
    Compared::Diff { body: shown.join("\n"), hunks: hunks.len(), live_only, sent_only }
}

struct Row {
    text: String,
    marker: char,
    named: bool,
}

struct Budget {
    left: i64,
    spent: bool,
    deadline: Instant,
}

impl Budget {
    fn take(&mut self, cost: usize) -> bool {
        self.left -= cost as i64;
        if self.left < 0 || Instant::now() > self.deadline {
            self.spent = true;
        }
        self.spent
    }
}

fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

fn page_hidden(text: &str) -> String {
    hide_envelopes(text, Hide::Page)
}

fn fold(c: char) -> char {
    match c {
        '\u{ff1c}' | '\u{fe64}' | '\u{3008}' | '\u{27e8}' | '\u{2329}' | '\u{2039}' | '\u{2c2}' | '\u{1438}' | '\u{276c}' | '\u{276e}' | '\u{2770}'
        | '\u{29fc}' | '\u{226e}' | '\u{227a}' | '\u{22d6}' => '<',
        '\u{ff1e}' | '\u{fe65}' | '\u{3009}' | '\u{27e9}' | '\u{232a}' | '\u{203a}' | '\u{2c3}' | '\u{1433}' | '\u{276d}' | '\u{276f}' | '\u{2771}'
        | '\u{29fd}' | '\u{226f}' | '\u{227b}' | '\u{22d7}' => '>',
        '\u{ff0f}' | '\u{2215}' | '\u{2044}' => '/',
        other => other,
    }
}

fn cost(text: &[char]) -> usize {
    text.iter().map(|c| c.len_utf16() + if fold(*c) != *c { LOOKALIKE_COST } else { 0 }).sum()
}

fn ignorable(c: char) -> bool {
    static CLASS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[\s\p{Cf}\p{Default_Ignorable_Code_Point}\x{2800}\x{1D159}\x{13441}\x{13442}\x{FFFC}]$").expect("ignorable class")
    });
    let point = c as u32;
    let control = point <= 31
        || (127..=159).contains(&point)
        || matches!(point, 173 | 1564 | 8232 | 8233 | 65279 | 94180)
        || (8203..=8207).contains(&point)
        || (8234..=8238).contains(&point)
        || (8288..=8297).contains(&point)
        || (65024..=65039).contains(&point)
        || (65529..=65531).contains(&point)
        || (917504..=917999).contains(&point);
    control || CLASS.is_match(c.encode_utf8(&mut [0; 4]))
}

fn is_mark(c: char) -> bool {
    static MARK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\p{M}$").expect("mark class"));
    MARK.is_match(c.encode_utf8(&mut [0; 4]))
}

fn mark_after(chars: &[char], at: usize) -> bool {
    for &c in chars.iter().skip(at) {
        if is_mark(c) {
            return true;
        }
        if !ignorable(c) {
            return false;
        }
    }
    false
}

fn combining_lead(text: &str) -> bool {
    text.split('\n').any(|line| mark_after(&line.chars().collect::<Vec<_>>(), 0))
}

fn last_close(chars: &[char]) -> Option<usize> {
    (0..chars.len()).rev().find(|&at| chars[at] == '>' && !mark_after(chars, at + 1))
}

fn trim_ignorable(chars: &[char]) -> &[char] {
    let end = chars.iter().rposition(|c| !ignorable(*c)).map_or(0, |at| at + 1);
    let start = chars[..end].iter().position(|c| !ignorable(*c)).unwrap_or(end);
    &chars[start..end]
}

fn could_open_tag(name: &[char], budget: &mut Budget) -> bool {
    let end = name.iter().rposition(|c| !ignorable(*c)).map_or(0, |at| at + 1);
    let name: String = name[..end].iter().collect();
    ARTIFACT_TAGS.iter().any(|tag| {
        (0..=tag.len()).any(|cut| {
            let candidate = format!("<{name}{}>", &tag[cut..]);
            budget.take(units(&candidate)) || page_hidden(&candidate) != candidate
        })
    })
}

fn tail_opens_tag(line: &str, budget: &mut Budget) -> bool {
    let chars: Vec<char> = line.chars().collect();
    let tail = &chars[last_close(&chars).map_or(0, |at| at + 1)..];
    if budget.take(cost(tail)) {
        return true;
    }
    let folded: Vec<char> = tail.iter().map(|c| fold(*c)).collect();
    folded.iter().rposition(|c| *c == '<').is_some_and(|at| could_open_tag(&folded[at + 1..], budget))
}

fn head_rewrites(line: &str, budget: &mut Budget) -> bool {
    budget.take(2 * units(line)) || page_hidden(&format!("<{line}")) != format!("<{}", page_hidden(line))
}

fn tag_opened_before_hunk(sent: &str, hunks: &[Hunk], budget: &mut Budget) -> bool {
    let all: Vec<char> = sent.chars().collect();
    if budget.take(cost(&all)) {
        return true;
    }
    let raw: Vec<Vec<char>> = sent.split('\n').map(|line| line.chars().collect()).collect();
    let folded: Vec<Vec<char>> = raw.iter().map(|line| line.iter().map(|c| fold(*c)).collect()).collect();
    let mut row = 0;
    let mut open: Option<usize> = None;
    for hunk in hunks {
        let stop = hunk.old_start.saturating_sub(1).min(raw.len());
        while row < stop {
            match last_close(&raw[row]) {
                Some(close) => open = folded[row][close + 1..].contains(&'<').then_some(row),
                None if open.is_none() && folded[row].contains(&'<') => open = Some(row),
                None => {}
            }
            row += 1;
        }
        let Some(from) = open.take() else {
            continue;
        };
        let mut joined: Vec<char> = Vec::new();
        let mut close_at: isize = -1;
        for (offset, line) in raw[from..stop].iter().enumerate() {
            let trimmed = trim_ignorable(line);
            let lead = line.iter().position(|c| !ignorable(*c)).unwrap_or(line.len());
            if offset > 0 {
                joined.push(JOIN);
            }
            if let Some(close) = last_close(line) {
                close_at = joined.len() as isize + close as isize - lead as isize;
            }
            joined.extend_from_slice(trimmed);
        }
        if budget.take(cost(&joined)) {
            return true;
        }
        let folded: Vec<char> = joined.iter().map(|c| fold(*c)).collect();
        let from_close = (close_at + 1).max(0) as usize;
        let tag = folded.iter().skip(from_close).position(|c| *c == '<').map_or(0, |at| from_close + at + 1);
        if could_open_tag(&folded[tag..], budget) {
            return true;
        }
    }
    false
}

fn forms_tag(rows: &[&Row], budget: &mut Budget) -> bool {
    let named: Vec<usize> = rows.iter().enumerate().filter(|(_, row)| row.named).map(|(at, _)| at).collect();
    if named.len() > MAX_NAMED {
        return true;
    }
    (0..1usize << named.len()).any(|mask| {
        let left_out: HashSet<usize> = named.iter().enumerate().filter(|(bit, _)| mask & (1 << bit) != 0).map(|(_, at)| *at).collect();
        let text = rows.iter().enumerate().filter(|(at, _)| !left_out.contains(at)).map(|(_, row)| row.text.as_str()).collect::<Vec<_>>().join("\n");
        crosses_lines(&text, budget)
    })
}

fn crosses_lines(text: &str, budget: &mut Budget) -> bool {
    if budget.take(units(text)) {
        return true;
    }
    let hidden = page_hidden(text);
    if hidden == text {
        return false;
    }
    let text: Vec<char> = text.chars().collect();
    let mut at = 0;
    let mut line_start = 0;
    let mut marked: Option<HashSet<usize>> = None;
    for c in hidden.chars() {
        if at < text.len() && text[at] == c {
            if c == '\n' {
                line_start = at + 1;
                marked = None;
            }
            at += 1;
            continue;
        }
        if marked.is_none() {
            let end = text[line_start..].iter().position(|c| *c == '\n').map_or(text.len(), |offset| line_start + offset);
            let line: String = text[line_start..end].iter().collect();
            if budget.take(units(&line)) {
                return true;
            }
            marked = Some(insertions(&line, &page_hidden(&line)));
        }
        if !marked.as_ref().is_some_and(|marked| marked.contains(&(at - line_start))) {
            return true;
        }
    }
    false
}

fn insertions(text: &str, hidden: &str) -> HashSet<usize> {
    let text: Vec<char> = text.chars().collect();
    let mut at = 0;
    let mut out = HashSet::new();
    for c in hidden.chars() {
        if at < text.len() && text[at] == c {
            at += 1;
        } else {
            out.insert(at);
        }
    }
    out
}
