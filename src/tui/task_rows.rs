use fancy_regex::Regex as FancyRegex;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use regex::Regex;
use std::sync::LazyLock;

use super::markdown::Theme;

const ENVELOPE: &str = "task-notification";
const BASH_PREFIX: &str = super::agents_panel::BACKGROUND_COMMAND_PREFIX;
const REMOTE_PREFIX: &str = super::agents_panel::REMOTE_TASK_PREFIX;
const MONITOR_PREFIX: &str = "Monitor event: \"";
const MONITOR_LABEL: &str = "Monitor event:";
const MONITOR_TEXT_CAP: usize = 500;
const MONITOR_DESCRIPTION_MIN: usize = 12;
const SEPARATOR: &str = " \u{b7} ";
const GLYPH_COLUMNS: usize = 2;

pub(super) fn tag<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    if text.trim().is_empty() || name.trim().is_empty() {
        return None;
    }
    let lower = text.to_ascii_lowercase();
    let name = name.to_ascii_lowercase();
    let open = format!("<{name}");
    let close = format!("</{name}>");
    let mut from = 0;
    loop {
        let bytes = lower.as_bytes();
        let start = (from..bytes.len()).find(|&at| {
            bytes[at..].starts_with(open.as_bytes())
                && bytes.get(at + open.len()).is_some_and(|next| *next == b'>' || next.is_ascii_whitespace())
        })?;
        let first_close = lower[from..].find(&close).map(|at| at + from)?;
        let head_end = lower[start + open.len()..].find('>').map(|at| at + start + open.len())?;
        let end = lower[head_end + 1..].find(&close).map(|at| at + head_end + 1)?;
        let body = &text[head_end + 1..end];
        let closed_before = first_close + close.len() <= start;
        if !body.is_empty() && !closed_before {
            return Some(body);
        }
        from = end + close.len();
    }
}

fn unescape(text: &str) -> String {
    text.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

fn envelope(text: &str) -> Option<&str> {
    let text = text.trim_start();
    if !text.starts_with(&format!("<{ENVELOPE}")) {
        return None;
    }
    let close = format!("</{ENVELOPE}>");
    let end = text.find(&close)? + close.len();
    text[end..].trim().is_empty().then(|| &text[..end])
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum FoldKind {
    Bash,
    Remote,
}

pub(super) fn fold_kind(text: &str) -> Option<FoldKind> {
    let envelope = envelope(text)?;
    let summary = tag(envelope, "summary").filter(|summary| !summary.contains('<'))?;
    if tag(envelope, "status") != Some("completed") {
        return None;
    }
    if summary.starts_with(BASH_PREFIX) {
        Some(FoldKind::Bash)
    } else if summary.starts_with(REMOTE_PREFIX) {
        Some(FoldKind::Remote)
    } else {
        None
    }
}

pub(super) fn fold_counts(kinds: &[Option<FoldKind>]) -> Vec<usize> {
    let mut counts = vec![1; kinds.len()];
    let mut at = 0;
    while at < kinds.len() {
        let Some(kind) = kinds[at] else {
            at += 1;
            continue;
        };
        let run = kinds[at..].iter().take_while(|other| **other == Some(kind)).count();
        if run > 1 {
            counts[at] = run;
            counts[at + 1..at + run].iter_mut().for_each(|count| *count = 0);
        }
        at += run;
    }
    counts
}

pub(super) fn folded_text(kind: FoldKind, count: usize) -> String {
    super::agents_panel::completed_group_notification(kind == FoldKind::Bash, count)
}

fn status_style(status: Option<&str>, theme: &Theme) -> Style {
    match status {
        Some("completed") => Style::default().fg(theme.success),
        Some("failed") => Style::default().fg(theme.error),
        Some("killed") => Style::default().fg(theme.warning),
        _ => Style::default(),
    }
}

pub(super) fn lines(text: &str, expanded: bool, width: u16, theme: &Theme, lines: &mut Vec<Line<'static>>) {
    if text.starts_with(&format!("<{ENVELOPE}>\n<task-type>artifact-room-view</task-type>\n")) {
        return;
    }
    let Some(summary) = tag(text, "summary").map(unescape) else { return };
    let status = tag(text, "status");
    let glyph = Span::styled("\u{23fa}", status_style(status, theme));
    let width = (width as usize).max(GLYPH_COLUMNS + 1);
    if !expanded {
        if let Some(event) = monitor_event(text) {
            let (headline, description) = monitor_fit(&event, width - GLYPH_COLUMNS);
            lines.push(Line::from(""));
            let mut spans = vec![glyph, Span::raw(" "), Span::raw(format!("{MONITOR_LABEL} {headline}"))];
            if let Some(description) = description {
                spans.push(Span::styled(format!("{SEPARATOR}{description}"), theme.dim_style()));
            }
            lines.push(truncate_line(spans, width));
            return;
        }
    }
    let shown = if expanded { summary } else { short_summary(&summary) };
    let shown: String = shown.chars().filter(|c| !c.is_control() || *c == '\n').collect();
    let duration = tag(text, "duration_ms")
        .and_then(|ms| ms.trim().parse::<f64>().ok())
        .filter(|ms| ms.is_finite() && *ms > 0.0)
        .map(|ms| format!("{SEPARATOR}{}", super::bash_footer::duration_text(ms as u64, false)));
    let whole = format!("{shown}{}", duration.as_deref().unwrap_or(""));
    lines.push(Line::from(""));
    let rows = super::panel::wrap_under(&whole, width - GLYPH_COLUMNS + 1);
    let count = rows.len();
    for (index, row) in rows.into_iter().enumerate() {
        let gutter = if index == 0 { glyph.clone() } else { Span::raw(" ") };
        let mut spans = vec![gutter, Span::raw(" ")];
        match duration.as_deref().filter(|suffix| index + 1 == count && row.ends_with(suffix.trim_start())) {
            Some(suffix) => {
                let suffix = if row.ends_with(suffix) { suffix } else { suffix.trim_start() };
                spans.push(Span::raw(row[..row.len() - suffix.len()].to_string()));
                spans.push(Span::styled(suffix.to_string(), theme.dim_style()));
            }
            None => spans.push(Span::raw(row)),
        }
        lines.push(Line::from(spans));
    }
}

const QUEUE_PREVIEW_CAP: usize = 3;

pub(super) fn queue_preview(mut texts: Vec<String>) -> Vec<String> {
    if texts.len() <= QUEUE_PREVIEW_CAP {
        return texts;
    }
    let rest = texts.len() - (QUEUE_PREVIEW_CAP - 1);
    texts.truncate(QUEUE_PREVIEW_CAP - 1);
    texts.push(format!(
        "<{ENVELOPE}>\n<summary>+{rest} more tasks completed</summary>\n<status>completed</status>\n</{ENVELOPE}>"
    ));
    texts
}

fn truncate_line(spans: Vec<Span<'static>>, width: usize) -> Line<'static> {
    use bun_width::StringWidth;
    let mut room = width;
    let mut out = Vec::new();
    let total: usize = spans.iter().map(|span| span.content.width()).sum();
    if total <= width {
        return Line::from(spans);
    }
    for span in spans {
        if room == 0 {
            break;
        }
        let cost = span.content.width();
        if cost < room {
            room -= cost;
            out.push(span);
        } else {
            let cut = crate::scheduled_firing::truncate_width(&span.content, room);
            out.push(Span::styled(cut, span.style));
            room = 0;
        }
    }
    Line::from(out)
}

struct MonitorEvent {
    description: String,
    headline: String,
}

fn monitor_event(text: &str) -> Option<MonitorEvent> {
    let envelope = envelope(text)?;
    let raw = tag(envelope, "summary").filter(|summary| !summary.contains('<'))?;
    let summary = unescape(raw);
    if !summary.starts_with(MONITOR_PREFIX) || !summary.ends_with('"') || summary.len() <= MONITOR_PREFIX.len() {
        return None;
    }
    let event = tag(envelope, "event").filter(|event| !event.contains('<'))?;
    let event = unescape(event);
    let headline = event.trim().lines()
        .map(|line| cap_chars(line.trim(), MONITOR_TEXT_CAP))
        .find(|line| !line.is_empty())?;
    let description = cap_chars(summary[MONITOR_PREFIX.len()..summary.len() - 1].trim(), MONITOR_TEXT_CAP);
    Some(MonitorEvent { description, headline })
}

fn cap_chars(text: &str, cap: usize) -> String {
    if text.chars().count() <= cap {
        text.to_string()
    } else {
        format!("{}\u{2026}", text.chars().take(cap - 1).collect::<String>())
    }
}

fn monitor_fit(event: &MonitorEvent, columns: usize) -> (String, Option<String>) {
    use bun_width::StringWidth;
    let room = columns.saturating_sub(MONITOR_LABEL.width() + 1).max(1);
    let headline = crate::scheduled_firing::truncate_width(&event.headline, room);
    let left = room.saturating_sub(headline.width() + SEPARATOR.width());
    let description = (!event.description.is_empty() && left >= MONITOR_DESCRIPTION_MIN)
        .then(|| crate::scheduled_firing::truncate_width(&event.description, left));
    (headline, description)
}

fn short_summary(summary: &str) -> String {
    let Some(last) = summary.rfind('"') else { return summary.to_string() };
    let tail = &summary[last + 1..];
    if !summary.starts_with(&format!("{BASH_PREFIX}\"")) || last <= BASH_PREFIX.len()
        || (tail != " completed" && tail != " completed (exit code 0)")
    {
        return summary.to_string();
    }
    let command = &summary[BASH_PREFIX.len() + 1..last];
    if command.contains('|') || command.contains(';') {
        return summary.to_string();
    }
    match command_label(command) {
        Some(label) => format!("{BASH_PREFIX}\"{label}\"{tail}"),
        None => summary.to_string(),
    }
}

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static pattern")
}

static PATH_WORD: LazyLock<FancyRegex> = LazyLock::new(|| {
    FancyRegex::new(r"(?i)^(?!-|//)(?!.*(?:^|/)(?:proc|sys|dev|etc|private)(?:/|$))(?!.*(?:^|/)\.(?!\.?(?:/|$)))[A-Za-z0-9_./-]{1,64}$")
        .expect("static pattern")
});
static SECRET_WORD: LazyLock<Regex> = LazyLock::new(|| re(
    r"(?i)[A-Za-z0-9]{20,}|sk-|ghp_|gho_|xox|AKIA|eyJ|memory|secret|credential|token|passw|api.?key|id_rsa|id_dsa|id_ed25519|id_ecdsa|_netrc|private.?key|signing.?key|passphrase|cookie|^/(?:private/)?etc(?:/|$)|~\d|\.(?:pem|key|p12|pfx|jks|ppk|env|keychain)(?:[._-]|$)",
));
static BROAD_PATH: LazyLock<Regex> = LazyLock::new(|| re(
    r"(?i)^~|(?:^|/)\.{1,2}(?:/|$)|//|^/$|^/(?:home|users|root|opt|mnt|media|volumes)(?:/[^/]*)?/?$|^/(?:etc|var|private|tmp|srv|run|usr|boot|library|system)(?:/|$)|^/(?:[^/]+/)*(?:home|users)/[^/]+/(?:library|appdata)\.*(?:/|$)",
));
static GREP_FLAGS: LazyLock<Regex> = LazyLock::new(|| re(r"^-[nilHwscrEF]+$"));
static RG_FLAGS: LazyLock<Regex> = LazyLock::new(|| re(r"^-[nilHwsc]+$"));
static CONTEXT_FLAG: LazyLock<Regex> = LazyLock::new(|| re(r"^-[ABCm]\d*$"));
static INCLUDE_FLAG: LazyLock<Regex> = LazyLock::new(|| re(
    r"^--(?:include|exclude)=\*\.(?:py|ts|tsx|js|jsx|go|rb|rs|java|c|h|cpp|md|json|ya?ml|toml|txt|css|html)$",
));
static LS_FLAGS: LazyLock<Regex> = LazyLock::new(|| re(r"^-[adlhtrS1]+$"));
static SED_PRINT: LazyLock<Regex> = LazyLock::new(|| re(r"^\d+(?:,(?:\d+|\$))?p$"));
static TEST_RUNNER: LazyLock<Regex> = LazyLock::new(|| re(
    r"^(?:(?:npm|pnpm|yarn|bun) (?:run )?test|vitest run|jest|pytest|python3? -m pytest|go test|cargo test)(?: |$)",
));
static PIPE_TAIL: LazyLock<Regex> = LazyLock::new(|| re(
    r"^(?:(?:head|tail)(?: -n \d+| -\d+)?|wc -l|sort(?: -[nr]+)?|uniq(?: -c)?)$",
));
static ECHO_PWD: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:echo(?: [A-Za-z0-9_./:=-]+)*|pwd)$"));
static GIT_STATUS: LazyLock<Regex> = LazyLock::new(|| re(r"^git status(?: -s| -sb| --short)?$"));
static GIT_DIFF: LazyLock<Regex> = LazyLock::new(|| re(r"^git diff(?: --stat| --cached| --staged| --name-only)*(?: (\S+))?$"));
static GIT_LOG: LazyLock<Regex> = LazyLock::new(|| re(r"^git log(?: --oneline| -\d+| --stat)*$"));
static CD_IN_COMMAND: LazyLock<Regex> = LazyLock::new(|| re(r"(?:^|;|&&) *cd "));

fn nameable(word: &str) -> bool {
    PATH_WORD.is_match(word).unwrap_or(false) && !SECRET_WORD.is_match(word)
}

fn sole_word<'a>(words: &[&'a str], flags: &Regex) -> Option<&'a str> {
    let rest: Vec<&str> = words.iter().copied().filter(|word| !flags.is_match(word)).collect();
    (rest.len() == 1 && nameable(rest[0])).then(|| rest[0])
}

fn read_target<'a>(program: &str, words: &[&'a str]) -> Option<&'a str> {
    let mut rest = Vec::new();
    let mut at = 0;
    while at < words.len() {
        let word = words[at];
        if word == "-n" {
            if program != "cat" {
                at += 1;
                let count = words.get(at).copied().unwrap_or("");
                if !re_count(count) {
                    return None;
                }
            }
        } else if !(word.starts_with('-') && word.len() > 1 && word[1..].bytes().all(|b| b.is_ascii_digit())) {
            rest.push(word);
        }
        at += 1;
    }
    (rest.len() == 1 && nameable(rest[0])).then(|| rest[0])
}

fn re_count(word: &str) -> bool {
    let digits = word.strip_prefix('-').unwrap_or(word);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

fn search_args<'a>(program: &str, words: &[&'a str]) -> Option<(&'a str, Option<&'a str>)> {
    let flags: &Regex = if program == "grep" { &GREP_FLAGS } else { &RG_FLAGS };
    let mut rest = Vec::new();
    let mut at = 0;
    while at < words.len() {
        let word = words[at];
        if INCLUDE_FLAG.is_match(word) || flags.is_match(word) {
            at += 1;
            continue;
        }
        if CONTEXT_FLAG.is_match(word) {
            if !word.ends_with(|c: char| c.is_ascii_digit()) {
                at += 1;
                let count = words.get(at).copied().unwrap_or("");
                if count.is_empty() || !count.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
            }
        } else if word.starts_with('-') {
            return None;
        } else {
            rest.push(word);
        }
        at += 1;
    }
    match rest.as_slice() {
        [pattern] => Some((pattern, None)),
        [pattern, path] => Some((pattern, Some(path))),
        _ => None,
    }
}

fn step_label(step: &str) -> Option<String> {
    let step = step.strip_suffix(" 2>/dev/null").or_else(|| step.strip_suffix(" 2>&1")).unwrap_or(step);
    if ECHO_PWD.is_match(step) {
        return Some(String::new());
    }
    if let Some(dir) = step.strip_prefix("cd ").filter(|dir| !dir.is_empty() && !dir.contains(char::is_whitespace)) {
        return (nameable(dir) && !BROAD_PATH.is_match(dir)).then(String::new);
    }
    if let Some(found) = TEST_RUNNER.find(step) {
        let plain = step[found.end()..].split(' ').all(|word| {
            let base = word.strip_suffix("/...").unwrap_or(word);
            word.is_empty() || matches!(word, "--" | "-q" | "-v" | "-x") || (nameable(base) && !word.starts_with('/') && !base.contains(".."))
        });
        return plain.then(|| "Run tests".to_string());
    }
    let mut words = step.split(' ').filter(|word| !word.is_empty());
    let program = words.next().unwrap_or("");
    let args: Vec<&str> = words.collect();
    match program {
        "cat" | "head" | "tail" | "wc" => {
            let target = if program == "wc" { sole_word(&args, &re(r"^-[lcw]+$")) } else { read_target(program, &args) };
            return target.map(|target| format!("Read {target}"));
        }
        "sed" => {
            let target = (args.first() == Some(&"-n") && args.get(1).is_some_and(|range| SED_PRINT.is_match(range)))
                .then(|| sole_word(&args[2..], &re(r"^$")))
                .flatten();
            return target.map(|target| format!("Read {target}"));
        }
        "ls" => {
            if args.iter().all(|word| LS_FLAGS.is_match(word)) {
                return Some("List files".into());
            }
            return sole_word(&args, &LS_FLAGS).map(|target| format!("List {target}"));
        }
        "grep" | "rg" => {
            let (pattern, path) = search_args(program, &args)?;
            static RECURSIVE: LazyLock<Regex> = LazyLock::new(|| re(r"^-[^-]*[rR]"));
            let recursive = program == "rg" || args.iter().any(|word| RECURSIVE.is_match(word));
            if recursive && BROAD_PATH.is_match(path.unwrap_or("")) || !nameable(pattern) || path.is_some_and(|path| !nameable(path)) {
                return None;
            }
            return Some(match path {
                None => format!("Search for {pattern}"),
                Some(path) => format!("Search for {pattern} in {path}"),
            });
        }
        _ => {}
    }
    if GIT_STATUS.is_match(step) {
        return Some("Check for changes".into());
    }
    if let Some(diff) = GIT_DIFF.captures(step) {
        return diff.get(1).is_none_or(|path| nameable(path.as_str())).then(|| "Read the diff".to_string());
    }
    if GIT_LOG.is_match(step) {
        return Some("Read the commit history".into());
    }
    None
}

fn command_label(command: &str) -> Option<String> {
    if CD_IN_COMMAND.is_match(command) || command.len() > 2000 || command.chars().any(|c| !(' '..='~').contains(&c))
        || command.contains(['`', '$', '\\', '(', ')', '\'', '"', '<', '{', '}']) || command.contains("||")
    {
        return None;
    }
    static SPLIT: LazyLock<Regex> = LazyLock::new(|| re(r" *(?:;|&&) *"));
    static PIPE: LazyLock<Regex> = LazyLock::new(|| re(r" *\| *"));
    static QUIET: LazyLock<Regex> = LazyLock::new(|| re(r" 2>(?:/dev/null|&1)( |$)"));
    let mut labels: Vec<String> = Vec::new();
    for step in SPLIT.split(command.trim()) {
        let mut parts = PIPE.split(step);
        let head = parts.next().unwrap_or("");
        if QUIET.replace_all(step, "$1").contains(['>', '&']) {
            return None;
        }
        if parts.any(|part| !PIPE_TAIL.is_match(part)) {
            return None;
        }
        let label = step_label(head)?;
        if !label.is_empty() && !labels.contains(&label) {
            labels.push(label);
        }
    }
    let lower_first = |text: &str| {
        let mut chars = text.chars();
        chars.next().map(|first| first.to_lowercase().chain(chars).collect::<String>()).unwrap_or_default()
    };
    match labels.as_slice() {
        [] => None,
        [only] => Some(only.clone()),
        [first, second] => Some(format!("{first} and {}", lower_first(second))),
        [first, second, rest @ ..] => Some(format!("{first}, {}, and {} more", lower_first(second), rest.len())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(status: &str, summary: &str) -> String {
        format!("<task-notification>\n<task-id>b1</task-id>\n<status>{status}</status>\n<summary>{summary}</summary>\n</task-notification>")
    }

    #[test]
    fn the_queue_preview_shows_two_notifications_then_how_many_more_completed() {
        let three: Vec<String> = (0..3).map(|n| note("completed", &format!("Agent \"a{n}\" finished"))).collect();
        assert_eq!(queue_preview(three.clone()), three, "three fit as they are");
        let five: Vec<String> = (0..5).map(|n| note("completed", &format!("Agent \"a{n}\" finished"))).collect();
        let shown = queue_preview(five.clone());
        assert_eq!(shown[..2], five[..2]);
        assert_eq!(shown.len(), 3);
        assert_eq!(tag(&shown[2], "summary"), Some("+3 more tasks completed"));
        assert_eq!(tag(&shown[2], "status"), Some("completed"));
        let mut rows = Vec::new();
        lines(&shown[2], false, 80, &Theme::default(), &mut rows);
        let text: Vec<String> = rows.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect();
        assert_eq!(text, ["", "\u{23fa} +3 more tasks completed"]);
    }

    #[test]
    fn consecutive_completed_commands_fold_into_one_row() {
        let items = [
            note("completed", "Background command \"make\" completed (exit code 0)"),
            note("completed", "Background command \"ls\" completed (exit code 0)"),
            note("completed", "Background command \"pwd\" completed (exit code 0)"),
            note("failed", "Background command \"x\" failed with exit code 1"),
            note("completed", "Remote task \"a\" completed"),
        ];
        let kinds: Vec<_> = items.iter().map(|text| fold_kind(text)).collect();
        assert_eq!(fold_counts(&kinds), vec![3, 0, 0, 1, 1]);
        assert_eq!(
            folded_text(FoldKind::Bash, 3),
            "<task-notification><status>completed</status><summary>3 background commands completed</summary></task-notification>"
        );
    }

    #[test]
    fn a_successful_command_summary_names_what_it_did() {
        assert_eq!(short_summary("Background command \"git status && cargo test\" completed (exit code 0)"),
            "Background command \"Check for changes and run tests\" completed (exit code 0)");
        assert_eq!(short_summary("Background command \"grep -rn foo src\" completed"), "Background command \"Search for foo in src\" completed");
        assert_eq!(short_summary("Background command \"cd /tmp && ls\" completed"), "Background command \"cd /tmp && ls\" completed");
        assert_eq!(short_summary("Background command \"cat .env\" completed"), "Background command \"cat .env\" completed");
        assert_eq!(short_summary("Background command \"make\" failed with exit code 2"), "Background command \"make\" failed with exit code 2");
    }

    #[test]
    fn an_agent_row_ends_in_its_elapsed_time() {
        let text = "<task-notification>\n<task-id>a1</task-id>\n<status>completed</status>\n<summary>Agent \"Audit\" finished</summary>\n<result>done</result>\n<usage><subagent_tokens>9</subagent_tokens><tool_uses>2</tool_uses><duration_ms>10925000</duration_ms></usage>\n</task-notification>";
        let mut rows = Vec::new();
        lines(text, false, 80, &Theme::default(), &mut rows);
        let last: String = rows.last().unwrap().spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(last, "\u{23fa} Agent \"Audit\" finished \u{b7} 3h 2m 5s");
        let none = "<task-notification>\n<task-id>a1</task-id>\n<status>failed</status>\n<summary>Agent \"Audit\" failed: x</summary>\n</task-notification>";
        rows.clear();
        lines(none, false, 80, &Theme::default(), &mut rows);
        let last: String = rows.last().unwrap().spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(last, "\u{23fa} Agent \"Audit\" failed: x");
    }
}
