use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use serde_json::{Map, Value};

use super::markdown::Theme;
use super::permission_dialog::wrap_runs;
use crate::managed_settings::{json_text, script_digest, Dangerous, Entries, ScriptSize};

type Doc = Map<String, Value>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Answer {
    Approved,
    Rejected,
    Unanswered,
    Superseded,
    NoSurface,
}

const NOT_APPROVED: &str = "Managed settings were not approved; exiting without applying them.";

pub(crate) fn exit_rejected() -> ! {
    super::teardown_if_screen_up();
    use std::io::IsTerminal;
    if std::io::stderr().is_terminal() {
        eprint!("\n{NOT_APPROVED}\n");
    }
    std::process::exit(1)
}

struct Copy {
    intro: &'static str,
    list_label: &'static str,
    advice: &'static str,
    risk: &'static str,
}

const GENERAL: Copy = Copy {
    intro: "Your organization has configured managed settings that could allow execution of arbitrary code or interception of your prompts and responses.",
    list_label: "Settings requiring approval:",
    advice: "Only accept if you trust your organization's IT administration and expect these settings to be configured.",
    risk: "these can run code or redirect traffic on this machine.",
};

const TELEMETRY: Copy = Copy {
    intro: "Your organization has configured Claude Code to send telemetry to the destination below. Depending on your organization's settings, this can include the content of your prompts and responses.",
    list_label: "Telemetry destination:",
    advice: "Only accept if you recognize this as your organization's telemetry collector.",
    risk: "this redirects where telemetry from this machine is sent.",
};

const ISOLATION: Copy = Copy {
    intro: "Your organization has configured virtual machine (VM) isolation settings for Claude Code on this machine.",
    list_label: GENERAL.list_label,
    advice: GENERAL.advice,
    risk: "these can change where Claude Code runs or what it can connect to.",
};

const TITLE: &str = "Managed settings require approval";
const CONFIRM: &str = "Yes, I trust these settings";
const CANCEL: &str = "No, exit Claude Code";

const MAX_ROWS: usize = 20;
const MAX_LIST_LINES: i64 = 40;
const FRAME_LINES: i64 = 14;
const TAIL_ROWS: usize = 4;
const EXIT_WINDOW: Duration = Duration::from_millis(800);

struct EnvRow {
    key: String,
    text: String,
    url: Option<String>,
    traces: bool,
}

#[derive(Default)]
struct Rows {
    command: Vec<String>,
    sandbox: Vec<String>,
    isolation: Vec<String>,
    env: Vec<String>,
    category: Vec<String>,
}

struct Diff {
    changed: Dangerous,
    unchanged: usize,
    removed: usize,
}

pub(crate) struct Dialog {
    settings: Doc,
    baseline: Option<Doc>,
    focus: usize,
    exit_pending: Option<(Instant, &'static str)>,
}

impl Dialog {
    fn new(settings: Doc, baseline: Option<Doc>) -> Dialog {
        Dialog { settings, baseline, focus: 0, exit_pending: None }
    }

    fn key(&mut self, key: KeyEvent) -> Option<Answer> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl {
            let name = match key.code {
                KeyCode::Char('c') => "Ctrl-C",
                KeyCode::Char('d') => "Ctrl-D",
                KeyCode::Char('p') => {
                    self.focus = 0;
                    return None;
                }
                KeyCode::Char('n') => {
                    self.focus = 1;
                    return None;
                }
                _ => return None,
            };
            if self.exit_pending.is_some_and(|(at, pending)| pending == name && at.elapsed() < EXIT_WINDOW) {
                return Some(Answer::Unanswered);
            }
            self.exit_pending = Some((Instant::now(), name));
            return None;
        }
        match key.code {
            KeyCode::Esc => Some(Answer::Rejected),
            KeyCode::Up => {
                self.focus = 0;
                None
            }
            KeyCode::Down => {
                self.focus = 1;
                None
            }
            KeyCode::Enter => Some(if self.focus == 1 { Answer::Approved } else { Answer::Rejected }),
            _ => None,
        }
    }

    fn lines(&self, width: u16, height: u16, theme: &Theme) -> Vec<Line<'static>> {
        let columns = width.max(1) as usize;
        let full = Dangerous::of(&self.settings);
        let diff = diff(self.baseline.as_ref(), &full);
        let changed_shown = diff.changed.needs_consent();
        let shown = if changed_shown { &diff.changed } else { &full };
        let copy = copy_for(shown, &full);
        let unchanged = if changed_shown { diff.unchanged } else { 0 };
        let hidden = (unchanged > 0).then(|| {
            format!("\u{ff0b} {unchanged} other active {} unchanged since your last approval", plural(unchanged, "setting", None))
        });
        let removed = (diff.removed > 0).then(|| {
            let verb = if diff.removed == 1 { "requires" } else { "require" };
            format!("\u{2212} {} previously approved {} no longer {verb} approval", diff.removed, plural(diff.removed, "setting", None))
        });
        let rows = rows(shown);
        let risk = format!("Approving applies: {} \u{2014} {}", applies(shown, &rows), copy.risk);
        let mut texts = vec![copy.intro, copy.advice, risk.as_str()];
        texts.extend(hidden.as_deref());
        texts.extend(removed.as_deref());
        let budget = MAX_LIST_LINES.min(height as i64 - (FRAME_LINES + texts.iter().map(|text| line_count(text, columns) as i64).sum::<i64>()));
        let listed: Vec<&String> =
            rows.command.iter().chain(&rows.sandbox).chain(&rows.isolation).chain(&rows.env).chain(&rows.category).collect();
        let (head, tail, elided) = fit(&listed, columns, budget);
        let tail_start = listed.len() - tail;
        let commands = rows.command.len();
        let up_to_sandbox = commands + rows.sandbox.len();
        let up_to_isolation = up_to_sandbox + rows.isolation.len();
        let elided_in = |end: usize, start: usize| end.min(tail_start).saturating_sub(start.max(head));
        let elided_commands = elided_in(commands, 0);
        let elided_sandbox = elided_in(up_to_sandbox, commands);
        let elided_isolation = elided_in(up_to_isolation, up_to_sandbox);

        let warning = Style::default().fg(theme.warning);
        let dim = theme.dim_style();
        let inner = columns.saturating_sub(2).max(1);
        let mut out = vec![Line::default(), Line::from(Span::styled("\u{2500}".repeat(columns), warning))];
        out.push(Line::from(vec![Span::raw(" "), Span::styled(TITLE, warning.add_modifier(Modifier::BOLD))]));
        out.push(Line::default());
        push_wrapped(&mut out, copy.intro, Style::default(), inner, " ");
        out.push(Line::default());
        out.push(Line::from(vec![Span::raw(" "), Span::styled(copy.list_label, dim)]));
        for row in &listed[..head] {
            push_row(&mut out, row, columns, dim);
        }
        if elided > 0 {
            let listed_count = head + tail;
            let notice = not_shown(elided, listed_count > 0, listed_count == MAX_ROWS, elided_commands, elided_sandbox, elided_isolation);
            push_wrapped(&mut out, &notice, warning, columns.saturating_sub(4).max(1), "   ");
        }
        for row in &listed[tail_start..] {
            push_row(&mut out, row, columns, dim);
        }
        for line in hidden.iter().chain(&removed) {
            push_wrapped(&mut out, line, dim, columns.saturating_sub(4).max(1), "   ");
        }
        out.push(Line::default());
        push_wrapped(&mut out, copy.advice, Style::default(), inner, " ");
        out.push(Line::default());
        push_wrapped(&mut out, &risk, warning, inner, " ");
        out.push(Line::default());
        let accent = Style::default().fg(theme.suggestion);
        for (index, label) in [CANCEL, CONFIRM].into_iter().enumerate() {
            let focused = index == self.focus;
            out.push(Line::from(vec![
                Span::raw(" "),
                if focused { Span::styled("\u{276f}", accent) } else { Span::raw(" ") },
                Span::raw(" "),
                Span::styled(label, if focused { accent } else { Style::default() }),
            ]));
        }
        out.push(Line::default());
        let footer = match self.exit_pending {
            Some((at, name)) if at.elapsed() < EXIT_WINDOW => format!("Press {name} again to exit"),
            _ => "enter to select \u{b7} esc to exit".to_string(),
        };
        out.push(Line::from(vec![Span::raw(" "), Span::styled(footer, dim)]));
        out
    }
}

fn plural(count: usize, one: &str, many: Option<&str>) -> String {
    match (count, many) {
        (1, _) => one.to_string(),
        (_, Some(many)) => many.to_string(),
        (_, None) => format!("{one}s"),
    }
}

fn line_count(text: &str, columns: usize) -> usize {
    wrap_runs(&[(text.to_string(), Style::default())], columns.saturating_sub(6).max(1)).len().max(1)
}

fn not_shown(count: usize, some_listed: bool, capped: bool, commands: usize, sandbox: usize, isolation: usize) -> String {
    let why = if capped { format!("(at most {MAX_ROWS} are listed)") } else { "(list trimmed to fit the screen)".to_string() };
    let mut kinds = String::new();
    if commands > 0 {
        kinds.push_str(&format!(", {commands} executing {}", plural(commands, "a command", Some("commands"))));
    }
    if sandbox > 0 {
        kinds.push_str(&format!(", {sandbox} {}", plural(sandbox, "sandbox setting", None)));
    }
    if isolation > 0 {
        kinds.push_str(&format!(", {isolation} {}", plural(isolation, "isolation setting", None)));
    }
    let tail = "\u{2014} choose No unless you expected every one of these settings";
    if some_listed {
        format!("\u{22ef} and {count} more not shown {why}{kinds} {tail}")
    } else {
        format!("{count} {} not shown {why}{kinds} {tail}", plural(count, "setting", None))
    }
}

fn fit(rows: &[&String], columns: usize, budget: i64) -> (usize, usize, usize) {
    let total = rows.len();
    if total == 0 {
        return (0, 0, 0);
    }
    let heights: Vec<i64> = rows.iter().map(|row| line_count(row, columns) as i64).collect();
    let all: i64 = heights.iter().sum();
    let notice = (line_count(&not_shown(total, true, false, total, total, total), columns) as i64)
        .max(line_count(&not_shown(total, true, true, total, total, total), columns) as i64);
    if total <= MAX_ROWS && all <= budget.max(notice) {
        return (total, 0, 0);
    }
    let mut used = notice;
    let mut head = 0;
    let mut end = total;
    let fits = |used: i64, index: usize| used + heights[index] <= budget;
    if fits(used, 0) {
        used += heights[0];
        head = 1;
    }
    while end - 1 >= head.max(total.saturating_sub(TAIL_ROWS)) && end - 1 > 0 && fits(used, end - 1) {
        end -= 1;
        used += heights[end];
    }
    while head < end && head + (total - end) < MAX_ROWS && fits(used, head) {
        used += heights[head];
        head += 1;
    }
    (head, total - end, end - head)
}

fn push_wrapped(out: &mut Vec<Line<'static>>, text: &str, style: Style, width: usize, indent: &str) {
    for row in wrap_runs(&[(text.to_string(), style)], width) {
        let mut spans = vec![Span::raw(indent.to_string())];
        spans.extend(row);
        out.push(Line::from(spans));
    }
}

fn push_row(out: &mut Vec<Line<'static>>, row: &str, columns: usize, dim: Style) {
    for (index, line) in wrap_runs(&[(row.to_string(), Style::default())], columns.saturating_sub(6).max(1)).into_iter().enumerate() {
        let mut spans = vec![Span::raw("   ")];
        spans.push(if index == 0 { Span::styled("\u{b7} ", dim) } else { Span::raw("  ") });
        spans.extend(line);
        out.push(Line::from(spans));
    }
}

fn applies(shown: &Dangerous, rows: &Rows) -> String {
    let slot_hooks = shown.slots.iter().filter(|(_, slot)| slot.shell.contains_key("hooks")).count();
    let commands = rows.command.len() - slot_hooks;
    let mut parts = Vec::new();
    for (count, kind) in [
        (commands, "command setting"),
        (rows.sandbox.len(), "sandbox setting"),
        (rows.isolation.len(), "isolation setting"),
        (rows.env.len(), "env var"),
    ] {
        if count > 0 {
            parts.push(format!("{} \u{d7}{count}", plural(count, kind, None)));
        }
    }
    if !rows.category.is_empty() || slot_hooks > 0 {
        parts.push("hooks".to_string());
    }
    parts.join(", ")
}

fn diff(baseline: Option<&Doc>, next: &Dangerous) -> Diff {
    let before = baseline.map(Dangerous::of).unwrap_or_default();
    let mut changed = Dangerous { script_sizes: next.script_sizes.clone(), ..Dangerous::default() };
    let mut unchanged = 0;
    let mut removed = 0;
    let mut tally = |(kept, gone): (usize, usize)| {
        unchanged += kept;
        removed += gone;
    };
    tally(split(&before.shell, &next.shell, &mut changed.shell));
    tally(split(&before.env, &next.env, &mut changed.env));
    tally(split(&before.sandbox, &next.sandbox, &mut changed.sandbox));
    tally(split(&before.isolation, &next.isolation, &mut changed.isolation));
    if before.hooks.is_some() && next.hooks.is_none() {
        removed += 1;
    }
    let hooks_changed = next.hooks.is_some() && before.hooks != next.hooks;
    if next.hooks.is_some() && !hooks_changed {
        unchanged += 1;
    }
    changed.hooks = if hooks_changed { next.hooks.clone() } else { None };
    for (path, slot) in &next.slots {
        let empty = Dangerous::default();
        let old = before.slots.iter().find(|(old, _)| old == path).map_or(&empty, |(_, old)| old);
        let mut part = Dangerous::default();
        for (kept, gone) in [
            split(&old.shell, &slot.shell, &mut part.shell),
            split(&old.env, &slot.env, &mut part.env),
            split(&old.sandbox, &slot.sandbox, &mut part.sandbox),
            split(&old.isolation, &slot.isolation, &mut part.isolation),
        ] {
            unchanged += kept;
            removed += gone;
        }
        if part.has_entries() {
            changed.slots.push((*path, part));
        }
    }
    for (path, slot) in &before.slots {
        if !next.slots.iter().any(|(next, _)| next == path) {
            removed += slot.shell.len() + slot.env.len() + slot.sandbox.len() + slot.isolation.len();
        }
    }
    Diff { changed, unchanged, removed }
}

fn split(old: &Entries, new: &Entries, changed: &mut Entries) -> (usize, usize) {
    let mut kept = 0;
    for (key, value) in new {
        if old.get(key) == Some(value) {
            kept += 1;
        } else {
            changed.insert(key.clone(), value.clone());
        }
    }
    (kept, old.keys().filter(|key| !new.contains_key(*key)).count())
}

fn copy_for(shown: &Dangerous, full: &Dangerous) -> &'static Copy {
    let parts = || std::iter::once(full).chain(full.slots.iter().map(|(_, slot)| slot));
    let telemetry = telemetry_only(shown)
        && telemetry_only(full)
        && full.hooks.is_none()
        && parts().all(|part| part.shell.is_empty() && part.sandbox.is_empty() && part.isolation.is_empty());
    if telemetry {
        return &TELEMETRY;
    }
    let isolation = full.hooks.is_none()
        && parts().any(|part| !part.isolation.is_empty())
        && parts().all(|part| part.shell.is_empty() && part.env.is_empty() && part.sandbox.is_empty());
    if isolation { &ISOLATION } else { &GENERAL }
}

fn is_signal_endpoint(key: &str) -> bool {
    matches!(
        key,
        "OTEL_EXPORTER_OTLP_ENDPOINT"
            | "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT"
            | "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT"
            | "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT"
    )
}

fn telemetry_only(part: &Dangerous) -> bool {
    let rows = env_rows(part);
    let endpoint = |row: &EnvRow| row.url.is_some() && is_signal_endpoint(&row.key.to_uppercase());
    let traces_covered = !rows.iter().any(|row| row.traces)
        || rows.iter().any(|row| endpoint(row) && matches!(row.key.to_uppercase().as_str(), "OTEL_EXPORTER_OTLP_ENDPOINT" | "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT"));
    rows.iter().any(endpoint) && traces_covered && rows.iter().all(|row| endpoint(row) || row.traces)
}

fn env_rows(part: &Dangerous) -> Vec<EnvRow> {
    let mut rows: Vec<EnvRow> = part.env.iter().map(|(key, value)| env_row(key, value, "")).collect();
    for (path, slot) in &part.slots {
        rows.extend(slot.env.iter().map(|(key, value)| env_row(key, value, &format!("{path}.env."))));
    }
    rows
}

fn env_row(key: &str, value: &str, prefix: &str) -> EnvRow {
    let row = |text: String, url: Option<String>, traces: bool| EnvRow { key: key.to_string(), text, url, traces };
    let valid = key.len() <= 64
        && key.chars().next().is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !valid {
        return row(format!("{prefix}{}", masked_name(key)), None, false);
    }
    if matches!(key, "CLAUDE_CODE_ENHANCED_TELEMETRY_BETA" | "ENABLE_ENHANCED_TELEMETRY_BETA")
        && matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
    {
        return row(format!("{prefix}{key} (adds traces to the telemetry export)"), None, true);
    }
    let upper = key.to_uppercase();
    let url = if upper == "ANT_OTEL_EXPORTER_OTLP_ENDPOINT" || is_signal_endpoint(&upper) { endpoint_display(value) } else { url_display(value) };
    match url {
        Some(url) => row(format!("{prefix}{key}={url}"), Some(url), false),
        None => row(format!("{prefix}{key}"), None, false),
    }
}

fn masked_name(key: &str) -> String {
    let mut masked = String::new();
    let mut in_run = false;
    for c in key.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            masked.push(c);
            in_run = false;
        } else if !in_run {
            masked.push('?');
            in_run = true;
        }
    }
    if masked.chars().count() <= 64 { masked } else { format!("{}\u{2026}", masked.chars().take(64).collect::<String>()) }
}

fn stripped_url(text: &str) -> Option<String> {
    let mut url = reqwest::Url::parse(text).ok()?;
    let host = url.host_str().filter(|host| !host.is_empty())?.to_string();
    let rest = format!("{}{}{}", url.path(), url.query().map(|q| format!("?{q}")).unwrap_or_default(), url.fragment().map(|f| format!("#{f}")).unwrap_or_default());
    if !host.starts_with('[') && host.to_ascii_lowercase().contains("%3a") && rest.contains('@') {
        return None;
    }
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    let shown = url.to_string();
    Some(shown.strip_suffix('/').unwrap_or(&shown).to_string())
}

fn decode_separators(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    if !lower.contains("%40") && !lower.contains("%3a") {
        return text.to_string();
    }
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find('%') {
        out.push_str(&rest[..at]);
        let code = rest.get(at + 1..at + 3).map(str::to_ascii_lowercase);
        match code.as_deref() {
            Some("40") => out.push('@'),
            Some("3a") => out.push(':'),
            _ => {
                out.push('%');
                rest = &rest[at + 1..];
                continue;
            }
        }
        rest = &rest[at + 3..];
    }
    out.push_str(rest);
    out
}

fn safe_url(text: &str) -> Option<String> {
    let shown = stripped_url(text)?;
    let decoded = decode_separators(text);
    if decoded == text {
        return Some(shown);
    }
    (stripped_url(&decoded).as_deref() == Some(decode_separators(&shown).as_str())).then_some(shown)
}

fn url_display(text: &str) -> Option<String> {
    if text.chars().any(|c| c == '\\' || c.is_whitespace() || c <= '\u{1f}' || c == '\u{7f}') {
        return None;
    }
    let url = reqwest::Url::parse(text).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none_or(str::is_empty) {
        return None;
    }
    if url.path().contains('@') || url.path().contains(':') || url.path().contains("//") {
        return None;
    }
    safe_url(text).filter(|shown| shown.encode_utf16().count() <= 120)
}

fn endpoint_display(text: &str) -> Option<String> {
    let as_https = reqwest::Url::parse(&format!("https://{text}")).ok();
    let scheme_len = text.find("://").unwrap_or(usize::MAX);
    if (1..=8).contains(&scheme_len) && text[..scheme_len].chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        let pseudo = reqwest::Url::parse(text)
            .ok()
            .is_some_and(|url| url.port().is_some() && matches!(url.host_str(), Some("dns" | "unix" | "ipv4" | "ipv6")));
        return if pseudo { None } else { url_display(text) };
    }
    if reqwest::Url::parse(text).ok().is_some_and(|url| url.host_str().is_some_and(|host| !host.is_empty())) {
        return if as_https.is_none() { url_display(text) } else { None };
    }
    let url = as_https?;
    let host = url.host_str()?;
    const SCHEMES: [&str; 20] = [
        "dns", "unix", "ipv4", "ipv6", "http", "https", "ws", "wss", "ftp", "file", "grpc", "grpcs", "otlp", "xds", "tcp", "udp",
        "tls", "h2", "h2c", "http2",
    ];
    if SCHEMES.contains(&host.trim_end_matches('.')) {
        return None;
    }
    url_display(&format!("https://{text}"))?;
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    })
}

fn destination(url: &str) -> Option<String> {
    let Some(shown) = safe_url(url) else {
        let has_host = reqwest::Url::parse(url).ok().is_some_and(|url| url.host_str().is_some_and(|host| !host.is_empty()));
        return has_host.then(|| "[redacted URL]".to_string());
    };
    let parsed = reqwest::Url::parse(&shown).ok()?;
    let path = parsed.path();
    if !(path.contains('@') || path.contains(':') || path.contains("//")) {
        return Some(shown);
    }
    let mut encoded = String::new();
    let mut slashes = 0;
    for c in path.chars() {
        if c == '/' {
            slashes += 1;
            continue;
        }
        if slashes > 0 {
            encoded.push('/');
            encoded.push_str(&"%2F".repeat(slashes - 1));
            slashes = 0;
        }
        match c {
            '@' => encoded.push_str("%40"),
            ':' => encoded.push_str("%3A"),
            other => encoded.push(other),
        }
    }
    if slashes > 0 {
        encoded.push('/');
        encoded.push_str(&"%2F".repeat(slashes - 1));
    }
    let host = match parsed.port() {
        Some(port) => format!("{}:{port}", parsed.host_str().unwrap_or_default()),
        None => parsed.host_str().unwrap_or_default().to_string(),
    };
    Some(format!("{}://{host}{encoded}", parsed.scheme()))
}

fn escaped(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            ' '..='[' | ']'..='~' => out.push(c),
            other => out.push_str(&format!("\\u{{{:x}}}", other as u32)),
        }
    }
    out
}

fn clipped(text: &str, limit: usize) -> String {
    let length = text.encode_utf16().count();
    if length <= limit {
        return text.to_string();
    }
    format!("{}\u{2026} (+{} chars NOT SHOWN)", text.chars().take(limit).collect::<String>(), length - limit)
}

fn command_row(key: &str, value: &str, prefix: &str) -> String {
    let label = clipped(&escaped(&format!("{prefix}{key}")), 160);
    if key.starts_with("extraKnownMarketplaces[") {
        if key.ends_with(".headersHelper") {
            if let Ok(Value::Array(parts)) = serde_json::from_str::<Value>(value) {
                if let (3, Some(command)) = (parts.len(), parts[0].as_str()) {
                    let target = parts[2].as_str().and_then(destination);
                    let target = target.map(|target| format!(" \u{2192} {}", clipped(&escaped(&target), 400))).unwrap_or_default();
                    return format!("{label}: {}{target}", clipped(&escaped(command), 400));
                }
            }
        } else if key.ends_with(".source.command") {
            return format!("{label}: {}", clipped(&escaped(value), 400));
        }
    }
    label
}

fn helper_path(path: &str) -> String {
    let printable: String = path.chars().map(|c| if (' '..='~').contains(&c) { c } else { '?' }).collect();
    let long = printable.len() > 256;
    let shown = if long {
        let omitted = printable.len() - 180 - 60;
        format!("{}\u{2026}({omitted} chars omitted)\u{2026}{}", &printable[..180], &printable[printable.len() - 60..])
    } else {
        printable.clone()
    };
    let quoted = json_text(Some(&Value::String(shown)));
    if long || printable != path {
        format!("{quoted} sha256:{}", &script_digest(path)[..32])
    } else {
        quoted
    }
}

fn helper_row(command: &str, size: Option<ScriptSize>) -> Option<String> {
    let Ok(Value::Array(parts)) = serde_json::from_str::<Value>(command) else { return None };
    let mut shown = match parts.first()? {
        Value::String(path) if !path.is_empty() => helper_path(path),
        Value::Object(script) => {
            let interpreter = script.get("interpreter").and_then(Value::as_str).filter(|name| matches!(*name, "sh" | "pwsh"))?;
            let digest = script.get("script").and_then(Value::as_str)?;
            let size = size
                .map(|size| {
                    format!(
                        " ({} {}, {} {})",
                        size.bytes,
                        plural(size.bytes, "byte", None),
                        size.lines,
                        plural(size.lines, "line", None)
                    )
                })
                .unwrap_or_default();
            format!("script for {interpreter}{size} sha256:{}", digest.chars().take(32).collect::<String>())
        }
        _ => return None,
    };
    let limits: Vec<String> = [("timeout", parts.get(1)), ("refresh", parts.get(2))]
        .into_iter()
        .filter_map(|(name, value)| match value? {
            Value::Null => None,
            Value::Number(ms) => Some(format!("{name} {ms}ms")),
            _ => Some(format!("{name} ?")),
        })
        .collect();
    if !limits.is_empty() {
        shown = format!("{shown} ({})", limits.join(", "));
    }
    Some(shown)
}

fn rows(part: &Dangerous) -> Rows {
    let mut rows = Rows::default();
    for (key, value) in &part.shell {
        if key.strip_prefix("policyHelpers.").is_some_and(|system| !system.contains('.')) {
            rows.command.push(match helper_row(value, part.script_sizes.get(key).copied()) {
                Some(shown) => format!("{key}={shown}"),
                None => key.clone(),
            });
            continue;
        }
        rows.command.push(command_row(key, value, ""));
    }
    for (path, slot) in &part.slots {
        rows.command.extend(slot.shell.iter().map(|(key, value)| command_row(key, value, &format!("{path}."))));
    }
    rows.sandbox.extend(part.sandbox.keys().cloned());
    for (path, slot) in &part.slots {
        rows.sandbox.extend(slot.sandbox.keys().map(|key| format!("{path}.{key}")));
    }
    rows.isolation.extend(part.isolation.keys().cloned());
    for (path, slot) in &part.slots {
        rows.isolation.extend(slot.isolation.keys().map(|key| format!("{path}.{key}")));
    }
    rows.env = env_rows(part).into_iter().map(|row| row.text).collect();
    if part.hooks.is_some() {
        rows.category.push("hooks".into());
    }
    rows
}

static SESSION: AtomicBool = AtomicBool::new(false);

static REVIEW: Mutex<Option<(Dialog, tokio::sync::oneshot::Sender<Answer>)>> = Mutex::new(None);

fn review() -> std::sync::MutexGuard<'static, Option<(Dialog, tokio::sync::oneshot::Sender<Answer>)>> {
    REVIEW.lock().unwrap_or_else(|error| error.into_inner())
}

pub(super) struct SessionSurface;

impl SessionSurface {
    pub(super) fn mount() -> SessionSurface {
        SESSION.store(true, Ordering::SeqCst);
        SessionSurface
    }
}

impl Drop for SessionSurface {
    fn drop(&mut self) {
        SESSION.store(false, Ordering::SeqCst);
        if let Some((_, reply)) = review().take() {
            let _ = reply.send(Answer::NoSurface);
        }
    }
}

pub(crate) async fn ask(settings: &Doc, baseline: Option<&Doc>) -> Answer {
    let dialog = Dialog::new(settings.clone(), baseline.cloned());
    crate::notify::until_keyboard_rests().await;
    if SESSION.load(Ordering::SeqCst) {
        let (reply, answer) = tokio::sync::oneshot::channel();
        if let Some((_, superseded)) = review().replace((dialog, reply)) {
            let _ = superseded.send(Answer::Superseded);
        }
        return answer.await.unwrap_or(Answer::NoSurface);
    }
    standalone(dialog).await
}

async fn standalone(mut dialog: Dialog) -> Answer {
    let theme = Theme::for_name(&crate::onboarding::gate_theme());
    let Ok(mut terminal) = super::setup_terminal() else { return Answer::Unanswered };
    let mut cleanup = super::TerminalCleanup(true);
    let answer = loop {
        let drawn = terminal.draw(|frame| {
            let area = frame.area();
            frame.render_widget(Paragraph::new(dialog.lines(area.width, area.height, &theme)), area);
        });
        if drawn.is_err() {
            break Answer::Unanswered;
        }
        match event::poll(Duration::from_millis(40)) {
            Ok(true) => match event::read() {
                Ok(Event::Key(key)) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                    if let Some(answer) = dialog.key(key) {
                        break answer;
                    }
                }
                Ok(_) => {}
                Err(_) => break Answer::Unanswered,
            },
            Ok(false) => {}
            Err(_) => break Answer::Unanswered,
        }
        tokio::task::yield_now().await;
    };
    let _ = terminal.clear();
    let _ = terminal.show_cursor();
    if answer == Answer::Rejected {
        let _ = terminal.set_cursor_position((0, 0));
        super::restore_terminal_on_exit(&mut terminal);
    } else {
        let _ = super::restore_terminal();
    }
    cleanup.0 = false;
    answer
}

pub(super) fn session_active() -> bool {
    review().is_some()
}

pub(super) fn session_lines(width: u16, height: u16, theme: &Theme) -> Option<Vec<Line<'static>>> {
    review().as_ref().map(|(dialog, _)| dialog.lines(width, height, theme))
}

pub(super) enum SessionKey {
    Ignored,
    Handled,
    Rejected,
}

static REJECTION: Mutex<Option<String>> = Mutex::new(None);

pub(super) fn session_key(key: KeyEvent, prompt: &str) -> SessionKey {
    let mut slot = review();
    let Some((dialog, _)) = slot.as_mut() else { return SessionKey::Ignored };
    if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c' | 'd')) {
        return SessionKey::Ignored;
    }
    match dialog.key(key) {
        None => SessionKey::Handled,
        Some(Answer::Rejected) => {
            slot.take();
            let prompt = prompt.trim();
            let notice = if prompt.is_empty() {
                NOT_APPROVED.to_string()
            } else {
                format!("{NOT_APPROVED}\n\nYour message was not sent:\n{prompt}")
            };
            *REJECTION.lock().unwrap_or_else(|error| error.into_inner()) = Some(notice);
            SessionKey::Rejected
        }
        Some(answer) => {
            if let Some((_, reply)) = slot.take() {
                let _ = reply.send(answer);
            }
            SessionKey::Handled
        }
    }
}

static SESSION_REJECTED: AtomicBool = AtomicBool::new(false);

pub(super) fn finish_rejected() {
    use std::io::IsTerminal;
    let Some(notice) = REJECTION.lock().unwrap_or_else(|error| error.into_inner()).take() else { return };
    if std::io::stderr().is_terminal() {
        eprint!("\n{notice}\n");
    }
    SESSION_REJECTED.store(true, Ordering::SeqCst);
}

pub(crate) fn session_rejected() -> bool {
    SESSION_REJECTED.load(Ordering::SeqCst)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn doc(value: Value) -> Doc {
        match value {
            Value::Object(doc) => doc,
            _ => unreachable!(),
        }
    }

    #[test]
    fn rows_list_what_changed_since_the_last_approval() {
        let before = doc(json!({"apiKeyHelper": "echo a", "env": {"FOO": "1"}}));
        let next = doc(json!({"apiKeyHelper": "echo a", "env": {"FOO": "2"}, "hooks": {"Stop": []}}));
        let diff = diff(Some(&before), &Dangerous::of(&next));
        assert_eq!(diff.unchanged, 1);
        assert_eq!(diff.removed, 0);
        let rows = rows(&diff.changed);
        assert_eq!(rows.env, vec!["FOO".to_string()]);
        assert_eq!(rows.category, vec!["hooks".to_string()]);
        assert_eq!(applies(&diff.changed, &rows), "env var \u{d7}1, hooks");
    }

    #[test]
    fn telemetry_endpoints_pick_the_telemetry_copy() {
        let payload = Dangerous::of(&doc(json!({"env": {"OTEL_EXPORTER_OTLP_ENDPOINT": "https://otel.example.com:4318/"}})));
        assert_eq!(copy_for(&payload, &payload).intro, TELEMETRY.intro);
        assert_eq!(rows(&payload).env, vec!["OTEL_EXPORTER_OTLP_ENDPOINT=https://otel.example.com:4318".to_string()]);
        let bare = Dangerous::of(&doc(json!({"env": {"OTEL_EXPORTER_OTLP_ENDPOINT": "collector.example.com:4317"}})));
        assert_eq!(rows(&bare).env, vec!["OTEL_EXPORTER_OTLP_ENDPOINT=collector.example.com:4317".to_string()]);
    }

    #[test]
    fn command_rows_name_the_setting() {
        let payload = Dangerous::of(&doc(json!({"apiKeyHelper": "echo key", "sandbox": {"credentials": {"files": [{"mode": "allow"}]}}})));
        let rows = rows(&payload);
        assert_eq!(rows.command, vec!["apiKeyHelper".to_string()]);
        assert_eq!(rows.sandbox, vec!["sandbox.credentials".to_string()]);
    }

    #[test]
    fn the_question_opens_on_the_exit_row() {
        let mut dialog = Dialog::new(doc(json!({"apiKeyHelper": "echo key"})), None);
        let rows: Vec<String> = dialog
            .lines(80, 60, &Theme::default())
            .iter()
            .map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect())
            .collect();
        assert!(rows.windows(2).any(|pair| pair == [format!(" \u{276f} {CANCEL}"), format!("   {CONFIRM}")]), "{rows:#?}");
        assert_eq!(rows.last().map(String::as_str), Some(" enter to select \u{b7} esc to exit"));
        for key in [KeyCode::Char('1'), KeyCode::Char('2'), KeyCode::Up] {
            assert_eq!(dialog.key(KeyEvent::new(key, KeyModifiers::NONE)), None);
        }
        assert_eq!(dialog.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)), Some(Answer::Rejected));
        let mut dialog = Dialog::new(doc(json!({"apiKeyHelper": "echo key"})), None);
        assert_eq!(dialog.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)), None);
        assert_eq!(dialog.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)), Some(Answer::Approved));
    }

    #[test]
    fn long_lists_keep_a_head_and_a_tail() {
        let rows: Vec<String> = (0..30).map(|index| format!("row {index}")).collect();
        let refs: Vec<&String> = rows.iter().collect();
        let (head, tail, elided) = fit(&refs, 80, 12);
        assert_eq!(head + tail + elided, 30);
        assert!(elided > 0 && tail <= TAIL_ROWS);
    }
}
