use std::io::{stdout, IsTerminal};
use std::time::{Duration, Instant};

use crossterm::{
    event::{self, DisableBracketedPaste, DisableFocusChange, EnableBracketedPaste, EnableFocusChange, Event, KeyCode, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
    Terminal, TerminalOptions, Viewport,
};
use bun_width::StringWidth;

use crate::agentview::{self, Args, ViewRow};
use crate::tui::{markdown::Theme, mouse_mode};

#[path = "fleetview/defaults.rs"]
mod defaults;
#[path = "fleetview/layout.rs"]
mod layout;
#[path = "fleetview/login.rs"]
mod login;
#[path = "fleetview/peek.rs"]
mod peek;
#[path = "fleetview/resume.rs"]
mod resume;
#[path = "fleetview/slash.rs"]
mod slash;
#[path = "fleetview/suggest.rs"]
mod suggest;
#[path = "fleetview/text_select.rs"]
mod text_select;

pub use mikmik_core::fleetview::{group_of, group_of_state};

const NEEDS: &str = "  Needs input";
const WORKING: &str = "  Working";
const COMPLETED: &str = "  Completed";
const NEEDS_HINT: &str = "  Sessions that have a question or need your decision land here";
const WORKING_HINT: &str =
    "  Sessions at work, even after you exit. New ones default to a git worktree";
const COMPLETED_HINT: &str = "  Finished sessions wait here for you to review";
const BLURB: &str = "  A different way to work with MikMik: hand off a bigger task than you would chat through, and MikMik organizes it in the sections above so you know when it needs you.";
const PLACEHOLDER: &str = "describe a task for a new session";
const EXIT_WINDOW: Duration = Duration::from_millis(800);

const REVIEW: &str = "  Ready for review";
const REVIEW_SECTION: usize = 3;

fn section(row: &ViewRow) -> usize {
    row.pr.section.unwrap_or_else(|| group_of(&row.state))
}

/// `j0n` (`/^\s*\/loop/i` on the intent or first prompt).
fn loops(row: &ViewRow) -> bool {
    let looped = |text: &str| text.trim_start().get(..5).is_some_and(|head| head.eq_ignore_ascii_case("/loop"));
    looped(&row.record.intent_text) || row.record.initial_prompt.as_deref().is_some_and(looped)
}

/// How a busy row's spinner moves (`Er`, 350532206).
#[derive(Clone, Copy, Default)]
struct Motion {
    elapsed_ms: u128,
    ghostty: bool,
    reduced: bool,
}

/// `Zr` (350532066): `∙` for a settled finished row, the spinner while the
/// session is busy, `✢` for a `/loop`, else `✻`.
fn glyph(row: &ViewRow, motion: Motion) -> &'static str {
    let terminal = matches!(row.record.state.as_str(), "done" | "failed" | "stopped");
    if terminal && row.record.tempo != "active" && !row.busy && !row.pr.waiting && !row.record.idle_session {
        return "\u{2219}";
    }
    if row.busy {
        return if motion.reduced { "\u{25cf}" } else { layout::spinner_frame(motion.ghostty, motion.elapsed_ms) };
    }
    if loops(row) { "\u{2722}" } else { "\u{273b}" }
}

/// `Wi` (350470307): an approval ask, which the peek opens to answer.
fn approval_row(row: &ViewRow) -> bool {
    let terminal = matches!(row.record.state.as_str(), "done" | "failed" | "stopped") && row.record.tempo != "active";
    !terminal && row.record.tempo == "blocked" && row.record.state != "blocked" && peek::approval_ask(row.needs.as_deref())
}

/// The row's detail column (`Na`, 350558600-350559300) where it depends on
/// focus: the origin's folder, the unstarted row's prompt hint, and the
/// transcript tail of an active row whose detail says nothing yet.
fn row_detail<'a>(row: &'a ViewRow, focused: bool, origin: bool) -> std::borrow::Cow<'a, str> {
    use std::borrow::Cow;
    let blocked = row.record.tempo == "blocked";
    let unstarted = blocked && row.needs.as_deref() == Some(crate::bg::NEEDS_PROMPT);
    let empty = row.detail.is_empty() || agentview::placeholder_detail(&row.detail);
    if origin && focused {
        if unstarted && (empty || row.needs.as_deref() == Some(row.detail.as_str())) {
            let name = std::path::Path::new(&row.cwd).file_name().map(|name| name.to_string_lossy().into_owned());
            return Cow::Owned(name.filter(|name| !name.is_empty()).unwrap_or_else(|| row.cwd.clone()));
        }
        return Cow::Borrowed(&row.detail);
    }
    if focused && !origin && unstarted {
        return Cow::Borrowed("space to send it a prompt");
    }
    if row.record.tempo == "active" && empty {
        if let Some(tail) = row.tail.as_deref().filter(|tail| !tail.is_empty()) {
            return Cow::Borrowed(tail);
        }
    }
    Cow::Borrowed(&row.detail)
}

fn age_text(ms: i64) -> String {
    if ms < 60_000 {
        return format!("{}s", ms.max(0) / 1000);
    }
    let minutes = ms / 60_000;
    if minutes < 60 {
        return format!("{minutes}m");
    }
    let hours = minutes / 60;
    if hours < 24 {
        return format!("{hours}h");
    }
    format!("{}d", hours / 24)
}

/// The label cell (`width: x + 2`, 350563154): the glyph, a space and the
/// name cut to the label column.
fn row_name(row: &ViewRow, detail_col: usize) -> String {
    truncate(&row.name, detail_col.saturating_sub(4))
}

fn row_line(row: &ViewRow, detail: &str, width: usize, detail_col: usize, age_width: usize, glyph: &str) -> String {
    let mut line = String::new();
    let width = width.saturating_sub(2);
    line.push_str(glyph);
    line.push(' ');
    line.push_str(&row_name(row, detail_col));
    while line.width() < detail_col {
        line.push(' ');
    }
    let age = age_text(row.age_ms);
    let prs = pr_label(row);
    let age_start = width.saturating_sub(age.width());
    let pr_start = prs.as_ref().map(|label| width.saturating_sub(5 + label.width()));
    let detail_end = pr_start.map(|start| start.saturating_sub(2)).unwrap_or(width.saturating_sub(age_width + 2));
    let detail = truncate(detail, detail_end.saturating_sub(detail_col));
    line.push_str(&detail);
    if let (Some(start), Some(label)) = (pr_start, prs.as_ref()) {
        while line.width() < start {
            line.push(' ');
        }
        line.push_str(label);
    }
    while line.width() < age_start {
        line.push(' ');
    }
    line.push_str(&age);
    line
}

fn pr_label(row: &ViewRow) -> Option<String> {
    match (row.prs, row.pr_id.as_deref()) {
        (0, _) => None,
        (1, Some(number)) => {
            let merge_request = row.pr.links.first().is_some_and(|href| {
                href.match_indices("/-/merge_requests/").any(|(at, found)| href[at + found.len()..].starts_with(|ch: char| ch.is_ascii_digit()))
            });
            Some(format!("{}{number}", if merge_request { "!" } else { "#" }))
        }
        (1, None) => Some("PR".to_string()),
        (count, _) => Some(format!("{count} PRs")),
    }
}

fn needs_you(row: &ViewRow) -> bool {
    row.pr.waiting || row.needs.as_deref().is_some_and(|needs| needs != crate::bg::NEEDS_PROMPT)
}

fn status_word(row: &ViewRow) -> Option<&'static str> {
    Some(match row.state.as_str() {
        "blocked" if needs_you(row) => "Needs you",
        "blocked" => "Idle",
        "working" if row.busy => "Working",
        "working" => "Idle",
        "done" => "Done",
        "stopped" => "Stopped",
        "failed" => "Failed",
        _ => return None,
    })
}

#[allow(clippy::too_many_arguments)]
fn styled_row_line(row: &ViewRow, detail: &str, width: usize, detail_col: usize, age_width: usize, theme: Option<&Theme>, selected: bool, repository: bool, armed: bool, origin: bool, glyph: &str) -> Line<'static> {
    let mut text = row_line(row, detail, width, detail_col, age_width, glyph);
    let glyph_start = 0;
    let width = width.saturating_sub(2);
    if selected {
        while text.width() < width { text.push(' '); }
    }
    let glyph_end = glyph_start + glyph.len();
    let name_end = glyph_end + 1 + row_name(row, detail_col).len();
    let background = Style::default();
    let dim = theme.map_or_else(|| background.fg(Color::Gray).add_modifier(Modifier::DIM), |theme| background.patch(theme.dim_style()));
    let warning = background.fg(theme.map_or(Color::LightYellow, |theme| theme.warning));
    // `yr` (350528914): the outcome's colour, none while busy, warning while
    // blocked, else dim.
    let tint = match row.state.as_str() {
        "done" => Some(background.fg(theme.map_or(Color::Green, |theme| theme.success))),
        "failed" => Some(background.fg(theme.map_or(Color::LightMagenta, |theme| theme.error))),
        "stopped" => Some(background.fg(theme.map_or(Color::Gray, |theme| theme.dim))),
        "blocked" => Some(warning),
        _ => None,
    };
    let word_style = if row.state == "blocked" && !needs_you(row) { dim } else { tint.unwrap_or(dim) };
    // `Ol`: a pull request needing attention lifts the glyph to warning.
    let upgraded = !row.busy && row.pr.attention && !matches!(row.state.as_str(), "blocked" | "failed");
    let glyph_style = if row.record.unhosted_session && row.record.state == "failed" {
        background.fg(theme.map_or(Color::LightMagenta, |theme| theme.error))
    } else if upgraded {
        warning
    } else if let Some(tint) = tint {
        tint
    } else if row.busy && selected {
        background.fg(theme.map_or(Color::White, |theme| theme.suggestion))
    } else {
        dim
    };
    let suffix = &text[name_end..];
    let after_leading_gap = suffix.trim_start_matches(' ');
    let leading_gap = &suffix[..suffix.len() - after_leading_gap.len()];
    let age_len = age_text(row.age_ms).len();
    let body_end = after_leading_gap.len().saturating_sub(age_len);
    let body = &after_leading_gap[..body_end];
    let detail = body.trim_end_matches(' ');
    let trailing_gap = &body[detail.len()..];
    let age = &after_leading_gap[body_end..];
    // `bold: isOrigin`; the name is dim unless focused or the origin.
    let name = if selected {
        background.fg(theme.map_or(Color::White, |theme| theme.suggestion))
    } else if origin {
        background
    } else { dim };
    let name = if origin { name.add_modifier(Modifier::BOLD) } else { name };
    let status = status_word(row).unwrap_or("");
    let (status, rest) = if repository && !status.is_empty() {
        detail.strip_prefix(status).map_or(("", detail), |rest| (status, rest))
    } else { ("", detail) };
    let rest_style = if armed { background.fg(theme.map_or(Color::LightMagenta, |theme| theme.error)) } else { dim };
    let badge = row.pr.tone.zip(theme).and_then(|(tone, theme)| {
        let label = pr_label(row).filter(|label| label != "PR")?;
        let head = rest.strip_suffix(label.as_str())?;
        let colour = match tone {
            crate::fleet_pr::Tone::Success => theme.success,
            crate::fleet_pr::Tone::Warning => theme.warning,
            crate::fleet_pr::Tone::Inactive => theme.dim,
            crate::fleet_pr::Tone::Merged => theme.mode_accept,
        };
        let style = background.fg(colour);
        Some((head, label, if selected { style } else { style.add_modifier(Modifier::DIM) }))
    });
    let mut spans = vec![
        Span::styled(text[..glyph_start].to_string(), background),
        Span::styled(text[glyph_start..glyph_end].to_string(), glyph_style),
        Span::styled(text[glyph_end..name_end].to_string(), name),
        Span::styled(leading_gap.to_string(), background),
        Span::styled(status.to_string(), word_style),
    ];
    match badge {
        Some((head, label, style)) => {
            let trimmed = head.trim_end_matches(' ');
            let mid_gap = &head[trimmed.len()..];
            spans.push(Span::styled(trimmed.to_string(), rest_style));
            spans.push(Span::styled(mid_gap.to_string(), background));
            spans.push(Span::styled(label, style));
        }
        None => {
            if rest == REMOVE_FAILED {
                let (reason, explanation) = rest.split_at("not removed".len());
                spans.push(Span::styled(reason.to_string(), background.fg(theme.map_or(Color::LightMagenta, |theme| theme.error))));
                spans.push(Span::styled(explanation.to_string(), dim));
            } else if let Some(label) = pr_label(row).filter(|label| rest.ends_with(label.as_str())) {
                let head = &rest[..rest.len() - label.len()];
                let trimmed = head.trim_end_matches(' ');
                let mid_gap = &head[trimmed.len()..];
                spans.push(Span::styled(trimmed.to_string(), rest_style));
                spans.push(Span::styled(mid_gap.to_string(), background));
                spans.push(Span::styled(label, rest_style));
            } else {
                spans.push(Span::styled(rest.to_string(), rest_style));
            }
        }
    }
    spans.push(Span::styled(trailing_gap.to_string(), background));
    spans.push(Span::styled(age.to_string(), dim));
    Line::from(spans)
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    let lead_len = text.len() - text.trim_start_matches(' ').len();
    let (lead, body) = text.split_at(lead_len);
    let mut line = String::from(lead);
    for word in body.split(' ') {
        if line == lead && word.is_empty() {
            continue;
        }
        let extra = if line == lead { word.len() } else { word.len() + 1 };
        if line != lead && (line.chars().count() + extra > width
            || (text == BLURB && !out.is_empty() && line.chars().count() + extra == width)) {
            out.push(line.clone());
            line = String::from(lead);
        }
        if line != lead {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() {
        out.push(line);
    }
    out
}

/// The defaults new sessions start with, as the footer's `Hi` chip
/// (350462290) shows them whenever any is not the default (`Ws`).
#[derive(Clone, Default)]
struct Chip {
    mode: Option<crate::permissions::Mode>,
    agent: Option<String>,
    model: Option<String>,
    effort: Option<String>,
}

impl Chip {
    /// The chip's parts: the permission mode in its colour (`LK`, 328327533),
    /// then dim `@agent`, model and effort.
    fn spans(&self, theme: Option<&Theme>) -> Vec<Span<'static>> {
        use crate::permissions::Mode;
        let mut items = Vec::new();
        if let Some(mode) = self.mode.filter(|mode| !matches!(mode, Mode::Default | Mode::Manual)) {
            let colour = theme.map(|theme| match mode {
                Mode::Auto => theme.warning,
                Mode::AcceptEdits => theme.mode_accept,
                Mode::Plan => theme.mode_plan,
                _ => theme.error,
            });
            let style = colour.map_or_else(Style::default, |colour| Style::default().fg(colour));
            items.push(Span::styled(format!("{} {}", mode.glyph(), mode.indicator()), style));
        }
        items.extend(self.agent.iter().map(|agent| Span::raw(format!("@{agent}"))));
        items.extend(self.model.iter().chain(&self.effort).map(|text| Span::raw(text.clone())));
        items
    }
}

/// What the footer says the keys do (`ku`, 350578302): the chip, then
/// `enter to …`, `space to …` from 55 columns, `ctrl+x to remove` from 80,
/// and the closing hint. Unstyled items are drawn dim.
#[allow(clippy::too_many_arguments)]
fn hint_actions(chrome: &Chrome<'_>, selection: Option<Selection>, rows: &[ViewRow], collapsed: &[bool], pending_delete: Option<&DeleteTarget>, width: usize, bash: Option<Color>) -> Vec<Span<'static>> {
    if let Some(target) = pending_delete.filter(|target| target.selected(selection, rows)) {
        let label = match target {
            DeleteTarget::Row { just_killed: false, .. } => target.armed_detail(),
            _ => "ctrl+x to confirm",
        };
        return vec![Span::raw(label)];
    }
    let mut items = chrome.chip.clone();
    let draft = chrome.draft;
    let focused = match selection {
        Some(Selection::Row(index)) => rows.get(index),
        _ => None,
    };
    let composing = !draft.is_empty();
    if (composing || (focused.is_some() && !chrome.starting)) && bash.is_none() && !chrome.repo_only {
        let verb = match focused {
            _ if composing => "create",
            // The session the composer left: enter goes back to it.
            Some(row) if crate::agentview::row_is_current(&row.id) => "return",
            Some(row) if resume_row(row) => "resume",
            _ => "open",
        };
        items.push(Span::raw(format!("enter to {verb}")));
    }
    if !composing {
        match selection {
            Some(Selection::Group(group)) => {
                let verb = if collapsed.get(group).copied().unwrap_or(false) { "expand" } else { "collapse" };
                items.push(Span::raw(format!("enter to {verb}")));
            }
            Some(Selection::Fold(_)) => items.push(Span::raw("enter to show all")),
            _ => {}
        }
    }
    if let Some(row) = focused.filter(|_| !composing && bash.is_none() && width >= 55) {
        items.push(Span::raw(if approval_row(row) { "space to see more" } else { "space to reply" }));
    }
    if width >= 80 && !composing && !chrome.starting {
        if focused.is_some() {
            items.push(Span::raw("ctrl+x to remove"));
        } else if !chrome.implicit_heading && matches!(selection, Some(Selection::Group(_))) {
            items.push(Span::raw("ctrl+x to remove all"));
        }
    }
    items.push(match bash {
        Some(colour) => Span::styled("! for shell mode", Style::default().fg(colour)),
        None if composing => Span::raw("esc twice to clear"),
        None => Span::raw("? for shortcuts"),
    });
    let find = crate::keybindings::agents_shortcut("agents:find");
    if composing && bash.is_none() && !find.is_empty() && !draft.trim_start().starts_with('!') && width >= 45 + find.width() {
        items.push(Span::raw(format!("{find} to find")));
    }
    items
}

/// A footer row: two columns in, `Lt`-joined, cut at the end with `…`.
fn footer_line(items: Vec<Span<'static>>, width: usize, theme: Option<&Theme>) -> Line<'static> {
    let dim = theme.map_or_else(|| Style::default().add_modifier(Modifier::DIM), Theme::dim_style);
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut push = |text: String, style: Style| match spans.last_mut() {
        Some(last) if last.style == style => last.content.to_mut().push_str(&text),
        _ => spans.push(Span::styled(text, style)),
    };
    for (index, item) in items.into_iter().enumerate() {
        if index > 0 {
            push(" \u{b7} ".to_string(), dim);
        }
        let style = if item.style == Style::default() { dim } else { item.style };
        push(item.content.into_owned(), style);
    }
    let mut room = width.saturating_sub(2);
    let total: usize = spans.iter().map(|span| span.content.as_ref().width()).sum();
    if total > room {
        let mut kept = Vec::new();
        room = room.saturating_sub(1);
        for span in spans {
            let size = span.content.as_ref().width();
            if size <= room {
                room -= size;
                kept.push(span);
                continue;
            }
            let mut cut = String::new();
            for grapheme in bun_width::graphemes::graphemes(&span.content) {
                let columns = bun_width::width(grapheme);
                if columns > room { break; }
                room -= columns;
                cut.push_str(grapheme);
            }
            cut.push('\u{2026}');
            kept.push(Span::styled(cut, span.style));
            break;
        }
        spans = kept;
    }
    spans.insert(0, Span::raw("  "));
    Line::from(spans)
}

fn input_rule(lines: &[Line]) -> Option<usize> {
    let is_rule = |line: &Line| {
        let mut chars = line.spans.iter().flat_map(|span| span.content.chars()).peekable();
        chars.peek().is_some() && chars.all(|ch| ch == '\u{2500}')
    };
    let bottom = lines.iter().rposition(is_rule)?;
    lines[..bottom].iter().rposition(is_rule)
}

fn blurb_rows(rows: &[ViewRow], width: usize, height: usize, classic: bool) -> usize {
    if !rows.iter().all(|row| crate::agentview::row_is_current(&row.id)) {
        return 0;
    }
    let blurb = wrap(BLURB, width).len();
    let notice = UPDATE_INSTALLED.load(std::sync::atomic::Ordering::Relaxed) || UPDATE_FAILED.load(std::sync::atomic::Ordering::Relaxed);
    let footer_height = 4 + usize::from(notice);
    1 + if classic { blurb } else { blurb.min(height.saturating_sub(footer_height + 1)) }
}

fn truncate(text: &str, width: usize) -> String {
    if text.width() <= width { return text.to_string(); }
    if width == 0 { return String::new(); }
    let mut out = String::new();
    let mut used = 0;
    for grapheme in bun_width::graphemes::graphemes(text) {
        let columns = bun_width::width(grapheme);
        if used + columns > width - 1 { break; }
        out.push_str(grapheme);
        used += columns;
    }
    out.push('…');
    out
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Selection {
    Group(usize),
    Row(usize),
    /// The `… N more` row that folds a section (350571165).
    Fold(usize),
}

enum FindRestore {
    Position(usize),
    NoMatches,
}

#[derive(Clone, PartialEq, Eq)]
enum GroupKey {
    Pinned,
    Status(usize),
    Repository(String),
}

struct Groups {
    keys: Vec<GroupKey>,
    members: Vec<Vec<usize>>,
    unfold: bool,
    /// The finished section's fold: its group and how many rows show.
    fold: Option<(usize, usize)>,
}

#[derive(Default)]
struct FindTerms {
    template: Option<String>,
    state: Option<String>,
    name: Option<String>,
    output: Option<String>,
    pr: Option<String>,
    url: Option<String>,
    text: String,
}

fn pr_reference(word: &str) -> Option<String> {
    static PATTERNS: std::sync::LazyLock<[regex::Regex; 3]> = std::sync::LazyLock::new(|| {
        [r"^#(\d+)$", r"/pull/(\d+)", r"/-/merge_requests/(\d+)"].map(|pattern| regex::Regex::new(pattern).expect("valid regex"))
    });
    PATTERNS.iter().find_map(|pattern| pattern.captures(word)).map(|found| found[1].to_string())
}

fn filter_prefix(text: &str) -> bool {
    matches!(text.as_bytes(), [b'a' | b'A' | b's' | b'S' | b'n' | b'N' | b'o' | b'O', b':', ..])
        && !text[2..].starts_with('\\')
}

fn find_label(text: &str) -> &str {
    if text.get(..2).is_some_and(|prefix| prefix.eq_ignore_ascii_case("n:")) { &text[2..] } else { text }
}

fn find_terms(query: &str) -> FindTerms {
    let mut terms = FindTerms::default();
    let mut words = Vec::new();
    for word in query.split_whitespace() {
        let lower = word.to_lowercase();
        let value = || Some(lower[2..].to_string()).filter(|value| !value.is_empty());
        match lower.get(..2) {
            Some("a:") => terms.template = value(),
            Some("s:") => terms.state = value(),
            Some("n:") if !lower[2..].starts_with('\\') => terms.name = value(),
            Some("o:") => terms.output = Some(lower[2..].to_string()),
            _ => match pr_reference(word) {
                Some(number) => terms.pr = Some(number),
                None if lower.starts_with("http://") || lower.starts_with("https://") => terms.url = Some(word.to_string()),
                None => words.push(lower),
            },
        }
    }
    terms.text = words.join(" ");
    terms
}

fn name_score(search: &agentview::RowRecord, name: &str) -> u8 {
    if name.is_empty() { return 0; }
    let own = search.name.as_deref().unwrap_or("");
    if own == name { 3 }
    else if own.contains(name) { 2 }
    else if search.display_intent.as_deref().is_some_and(|intent| intent.contains(name)) || search.intent.contains(name) { 1 }
    else { 0 }
}

impl FindTerms {
    fn is_empty(&self) -> bool {
        self.template.is_none() && self.state.is_none() && self.name.is_none() && self.output.is_none()
            && self.pr.is_none() && self.url.is_none() && self.text.is_empty()
    }

    fn keeps(&self, row: &ViewRow) -> bool {
        let search = &row.record;
        if self.template.as_deref().is_some_and(|template| !search.template.starts_with(template)) { return false; }
        if self.name.as_deref().is_some_and(|name| name_score(search, name) == 0) { return false; }
        if let Some(number) = &self.pr {
            let link = regex::Regex::new(&format!(r"/(?:pull|-/merge_requests)/{number}(?:\D|$)")).expect("valid regex");
            if !search.children.iter().any(|(id, href)| id == number || link.is_match(href))
                && !search.outputs.iter().any(|output| link.is_match(output)) {
                return false;
            }
        }
        if let Some(url) = &self.url {
            if !search.intent_text.contains(url.as_str()) && !search.initial_prompt.as_deref().is_some_and(|prompt| prompt.contains(url.as_str())) {
                return false;
            }
        }
        if let Some(output) = &self.output {
            if !search.outputs.iter().any(|value| value.to_lowercase().contains(output.as_str())) { return false; }
        }
        if let Some(state) = &self.state {
            let band = ["blocked", "active", "completed"][group_of(&row.state)];
            let title = match section(row) {
                0 => "needs input",
                1 => "working",
                REVIEW_SECTION => "ready for review",
                _ => "completed",
            };
            if !search.state.starts_with(state.as_str()) && !band.starts_with(state.as_str()) && !title.starts_with(state.as_str()) {
                return false;
            }
        }
        if self.text.is_empty() { return true; }
        let mut haystack = [search.name.as_deref().unwrap_or(""), &search.intent, &search.detail].join(" ");
        for output in &search.outputs {
            haystack.push(' ');
            haystack.push_str(&output.to_lowercase());
        }
        haystack.contains(&self.text)
    }
}

impl Groups {
    fn new(rows: &[ViewRow], repository: bool, pins: &[String]) -> Self {
        let mut keys: Vec<GroupKey> = if repository {
            let mut paths: Vec<_> = rows.iter().filter(|row| !pins.contains(&row.id))
                .map(|row| row.cwd.clone()).collect();
            paths.sort();
            paths.dedup();
            paths.into_iter().map(GroupKey::Repository).collect()
        } else {
            let mut keys: Vec<GroupKey> = (0..3).map(GroupKey::Status).collect();
            if rows.iter().any(|row| !pins.contains(&row.id) && section(row) == REVIEW_SECTION) {
                keys.insert(0, GroupKey::Status(REVIEW_SECTION));
            }
            keys
        };
        if rows.iter().any(|row| pins.contains(&row.id)) { keys.insert(0, GroupKey::Pinned); }
        let mut members = vec![Vec::new(); keys.len()];
        for (index, row) in rows.iter().enumerate() {
            let key = if pins.contains(&row.id) { GroupKey::Pinned }
                else if repository { GroupKey::Repository(row.cwd.clone()) }
                else { GroupKey::Status(section(row)) };
            if let Some(group) = keys.iter().position(|candidate| *candidate == key) {
                members[group].push(index);
            }
        }
        for (key, group) in keys.iter().zip(&mut members) {
            if matches!(key, GroupKey::Pinned | GroupKey::Repository(_)) {
                group.sort_by_key(|index| rows[*index].listing);
            }
            // Ready for review sorts by `stateSortOrder`, else the last update,
            // newest first.
            if *key == GroupKey::Status(REVIEW_SECTION) {
                group.sort_by(|left, right| rows[*right].pr.review_order.total_cmp(&rows[*left].pr.review_order));
            }
        }

        Self { keys, members, unfold: false, fold: None }
    }

    fn rows_before_completed(&self, collapsed: &[bool]) -> usize {
        let mut height = 0;
        for (index, members) in self.members.iter().enumerate() {
            if members.is_empty() { continue; }
            height += if height == 0 { 1 } else { 2 };
            if self.keys[index] != GroupKey::Status(2) && !collapsed.get(index).copied().unwrap_or(false) {
                height += members.len();
            }
        }
        height
    }

    fn fold_finished(&mut self, rows: &[ViewRow], terminal_rows: usize, collapsed: &[bool], initial: Option<&str>) {
        self.fold = None;
        if self.unfold { return; }
        let Some(done) = self.keys.iter().position(|key| *key == GroupKey::Status(2)) else { return };
        let cap = layout::done_cap(terminal_rows, self.rows_before_completed(collapsed));
        let members = &self.members[done];
        let orders: Vec<f64> = members.iter().map(|index| rows[*index].state_order).collect();
        let initial = initial.and_then(|id| members.iter().position(|index| rows[*index].id == id));
        self.fold = layout::fold_at(&orders, cap, initial).map(|at| (done, at));
    }

    /// The members drawn for `group`: all, or those above its fold.
    fn shown(&self, group: usize) -> &[usize] {
        match self.fold {
            Some((folded, at)) if folded == group && !self.unfold => &self.members[group][..at.min(self.members[group].len())],
            _ => &self.members[group],
        }
    }
    fn filter(&mut self, rows: &[ViewRow], query: &str) -> FindTerms {
        self.unfold = true;
        let terms = find_terms(query);
        if !terms.is_empty() {
            for group in &mut self.members {
                group.retain(|index| terms.keeps(&rows[*index]));
            }
        }
        terms
    }

    fn find_home(&self, rows: &[ViewRow], terms: &FindTerms) -> Option<Selection> {
        let mut members = self.members.iter().flatten().copied();
        let mut best = members.next()?;
        if let Some(name) = terms.name.as_deref() {
            let mut top = name_score(&rows[best].record, name);
            for index in members {
                let score = name_score(&rows[index].record, name);
                if score > top {
                    best = index;
                    top = score;
                }
            }
        }
        Some(Selection::Row(best))
    }

    fn row_group(&self, index: usize) -> Option<usize> {
        self.members.iter().position(|members| members.contains(&index))
    }

    fn hold(&mut self, index: usize, section: usize) {
        let Some(target) = self.keys.iter().position(|key| *key == GroupKey::Status(section)) else { return };
        let Some(current) = self.row_group(index) else { return };
        if current == target || !matches!(self.keys[current], GroupKey::Status(_)) { return; }
        self.members[current].retain(|member| *member != index);
        self.members[target].push(index);
        self.members[target].sort_unstable();
    }
}

fn group_key_matches(key: &GroupKey, row: &ViewRow, pins: &[String]) -> bool {
    match key {
        GroupKey::Pinned => pins.contains(&row.id),
        GroupKey::Status(group) => !pins.contains(&row.id) && section(row) == *group,
        GroupKey::Repository(path) => !pins.contains(&row.id) && &row.cwd == path,
    }
}

fn remap_collapsed(old: &Groups, new: &Groups, collapsed: &[bool]) -> Vec<bool> {
    new.keys.iter().map(|key| old.keys.iter().position(|old_key| old_key == key)
        .and_then(|index| collapsed.get(index)).copied().unwrap_or(false)).collect()
}

fn initial_grouped_selection(rows: &[ViewRow], groups: &Groups) -> Option<Selection> {
    let index = groups.members.iter().find_map(|members| members.first()).copied()?;
    if std::env::current_dir().map(|cwd| std::path::Path::new(&rows[index].cwd) != cwd).unwrap_or(false) {
        groups.row_group(index).map(Selection::Group)
    } else {
        Some(Selection::Row(index))
    }
}

fn resume_row(row: &ViewRow) -> bool {
    matches!(row.record.state.as_str(), "failed" | "stopped") || matches!(row.state.as_str(), "failed" | "stopped")
}

fn grouped_members_match(key: &GroupKey, members: &[DeleteMember], rows: &[ViewRow], pins: &[String]) -> bool {
    !members.is_empty()
        && rows.iter().filter(|row| group_key_matches(key, row, pins))
            .all(|row| members.iter().any(|member| member.id == row.id))
        && members.iter().all(|member| rows.iter().any(|row| {
            row.id == member.id && row.state == member.state
                && (!matches!(key, GroupKey::Repository(_) | GroupKey::Pinned) || group_key_matches(key, row, pins))
        }))
}
#[derive(Clone)]
struct DeleteMember {
    id: String,
    identity: Option<crate::bg::JobIdentity>,
    state: String,
    status: Option<crate::bg::JobStatus>,
    version: Option<crate::bg::JobVersion>,
    action_eligible: bool,
}

fn record_finished(id: &str) -> bool {
    crate::bg::job_record(id).is_some_and(|record| {
        let text = |key: &str| record.get(key).and_then(|value| value.as_str()).unwrap_or_default().to_owned();
        matches!(text("state").as_str(), "done" | "failed" | "stopped") && text("tempo") != "active"
    })
}

const REMOVE_FAILED: &str = "not removed · session may still be running";

// Hostless sessions stop asynchronously. A second ctrl+x hides the row
// while removal waits for the process to disappear; a timeout restores it.
struct SidecarStop {
    id: String,
    identity: crate::bg::JobIdentity,
    pid: u32,
    stop_deadline: Option<Instant>,
    remove_deadline: Option<Instant>,
    grouped: bool,
}

impl SidecarStop {
    fn start(id: &str, identity: &crate::bg::JobIdentity, remove: bool) -> Result<Self, String> {
        let pid = crate::bg::stop_sidecar(id, identity)?;
        let deadline = Instant::now() + crate::bg::SIDECAR_WAIT;
        Ok(Self {
            id: id.to_string(), identity: identity.clone(), pid,
            stop_deadline: (!remove).then_some(deadline),
            remove_deadline: remove.then_some(deadline),
            grouped: remove,
        })
    }
}

enum DeleteTarget {
    Row { id: String, just_killed: bool, held: Option<usize> },
    Group { group: usize, members: Vec<DeleteMember>, valid: bool, deferred_stop: bool },
}

impl DeleteTarget {
    fn selected(&self, selection: Option<Selection>, rows: &[ViewRow]) -> bool {
        match (self, selection) {
            (Self::Row { id, .. }, Some(Selection::Row(index))) => rows.get(index).is_some_and(|row| &row.id == id),
            (Self::Group { group, .. }, Some(Selection::Group(selected))) => *group == selected,
            _ => false,
        }
    }

    fn contains(&self, row: &ViewRow) -> bool {
        match self {
            Self::Row { id, .. } => &row.id == id,
            Self::Group { members, .. } => members.iter().any(|member| member.id == row.id),
        }
    }

    fn armed_detail(&self) -> &'static str {
        match self {
            Self::Row { just_killed: true, .. } => "stopped \u{b7} ctrl+x again to remove",
            _ => "ctrl+x again to remove",
        }
    }
}

#[cfg(test)]
fn group_matches(group: usize, members: &[DeleteMember], rows: &[ViewRow]) -> bool {
    !members.is_empty()
        && rows.iter().filter(|row| group_of(&row.state) == group)
            .all(|row| members.iter().any(|member| member.id == row.id))
        && members.iter().all(|member| {
            rows.iter().any(|row| row.id == member.id && row.state == member.state)
        })
}

fn group_action(members: &[DeleteMember], mut action: impl FnMut(&DeleteMember) -> Result<(), String>) -> (Vec<String>, Vec<String>) {
    let mut succeeded = Vec::new();
    let mut errors = Vec::new();
    for member in members {
        match action(member) {
            Ok(()) => succeeded.push(member.id.clone()),
            Err(error) => errors.push(error),
        }
    }
    (succeeded, errors)
}

fn group_evict(members: &[DeleteMember], panel: &Panel, mut evict: impl FnMut(&DeleteMember, &[String]) -> Result<(), String>) -> (Vec<String>, Vec<String>) {
    let mut removed = Vec::new();
    for member in members.iter().filter(|member| matches!(panel, Panel::Normal) || member.action_eligible) {
        match evict(member, &removed) {
            Ok(()) => removed.push(member.id.clone()),
            Err(error) => return (removed, vec![error]),
        }
    }
    (removed, Vec::new())
}

fn group_remove(members: &[DeleteMember], mut remove: impl FnMut(&DeleteMember, &[String]) -> Result<(), crate::bg::RemoveError>) -> (Vec<String>, Vec<String>) {
    let mut removed = Vec::new();
    let mut errors = Vec::new();
    for (index, member) in members.iter().enumerate() {
        match remove(member, &removed) {
            Ok(()) => removed.push(member.id.clone()),
            Err(crate::bg::RemoveError::Other(error)) => errors.push(error),
            Err(crate::bg::RemoveError::Changed(error)) => {
                errors.push(error);
                errors.extend(members[index + 1..].iter().map(|item| format!("Not removed {}: the group changed.", item.id)));
                break;
            }
        }
    }
    (removed, errors)
}

fn status_page(status: &str, width: usize, height: usize, offset: usize) -> (Vec<String>, usize, usize) {
    let messages: Vec<_> = status.lines().flat_map(|line| wrap(line, width))
        .map(|line| truncate(&line, width)).collect();
    let page_size = height.saturating_sub(6).max(1);
    let start = offset.min(messages.len().saturating_sub(page_size));
    let end = (start + page_size).min(messages.len());
    (messages[start..end].to_vec(), start, messages.len())
}

fn confirm_delete(pending: &mut Option<DeleteTarget>, id: &str) -> bool {
    matches!(pending.take(), Some(DeleteTarget::Row { id: pending_id, .. }) if pending_id == id)
}

fn snapshot_rows(args: &Args, prs: &mut crate::fleet_pr::FleetPrs) -> (Vec<ViewRow>, std::collections::HashMap<String, Option<crate::bg::JobIdentity>>) {
    let first = agentview::view_rows(args);
    let identities: std::collections::HashMap<_, _> = first.iter()
        .map(|row| (row.id.clone(), crate::bg::job_identity(&row.id))).collect();
    let mut rows = agentview::view_rows(args);
    prs.load(&mut rows);
    let stable = rows.iter().map(|row| {
        let before = identities.get(&row.id).cloned().flatten();
        let after = crate::bg::job_identity(&row.id);
        (row.id.clone(), if before == after { before } else { None })
    }).collect();
    (rows, stable)
}

fn notify_agents(watch: &mut crate::notify::AgentWatch, args: &Args, initial_job: Option<&str>) {
    let rows = agentview::notify_rows(args, initial_job);
    watch.observe(rows.iter().map(|row| crate::notify::AgentRow {
        id: &row.id,
        band: row.band,
        label: &row.label,
        needs: row.needs.as_deref(),
        outcome: row.outcome,
        self_driving: row.self_driving,
    }));
    crate::notify::flush();
}

fn displayed_group_versions(
    args: &Args, rows: &[ViewRow], identities: &std::collections::HashMap<String, Option<crate::bg::JobIdentity>>,
    key: &GroupKey, pins: &[String],
) -> Option<std::collections::HashMap<String, crate::bg::JobVersion>> {
    let selected: Vec<_> = rows.iter().filter(|row| group_key_matches(key, row, pins)).collect();
    if selected.is_empty() { return None; }
    let versions: std::collections::HashMap<_, _> = selected.iter()
        .map(|row| Some((row.id.clone(), crate::bg::job_version(&row.id)?)))
        .collect::<Option<_>>()?;
    let current = agentview::view_rows(args);
    if current.iter().filter(|row| group_key_matches(key, row, pins)).count() != selected.len()
        || selected.iter().any(|row| {
            !current.iter().any(|item| item.id == row.id && item.state == row.state
                && item.cwd == row.cwd && item.name == row.name && item.detail == row.detail
                && group_key_matches(key, item, pins))
                || identities.get(&row.id).and_then(|identity| identity.as_ref())
                    != crate::bg::job_identity(&row.id).as_ref()
                || identities.get(&row.id).and_then(|identity| identity.as_ref()).is_none()
                || versions.get(&row.id) != crate::bg::job_version(&row.id).as_ref()
        }) {
        return None;
    }
    Some(versions)
}

fn selectable_grouped(groups: &Groups, collapsed: &[bool]) -> Vec<Selection> {
    let mut items = Vec::new();
    for (group, members) in groups.members.iter().enumerate() {
        if !members.is_empty() {
            items.push(Selection::Group(group));
            if groups.unfold || !collapsed.get(group).copied().unwrap_or(false) {
                let shown = groups.shown(group);
                items.extend(shown.iter().copied().map(Selection::Row));
                if shown.len() < members.len() {
                    items.push(Selection::Fold(group));
                }
            }
        }
    }
    items
}

#[cfg(test)]
fn selectable(rows: &[ViewRow], collapsed: &[bool]) -> Vec<Selection> {
    selectable_grouped(&Groups::new(rows, false, &[]), collapsed)
}

fn jump_group(items: &[Selection], selection: Option<Selection>, down: bool) -> Option<Selection> {
    let position = selection.and_then(|selected| items.iter().position(|item| *item == selected))?;
    if down {
        items.iter().skip(position + 1).find(|item| matches!(item, Selection::Group(_))).copied()
    } else {
        items[..position].iter().rev().find(|item| matches!(item, Selection::Group(_))).copied()
    }
}

fn for_graphemes<'a>(text: &'a str, mut visit: impl FnMut(usize, &'a str) -> bool) {
    for (offset, grapheme) in bun_width::graphemes::indices(text) {
        if !visit(offset, grapheme) { return; }
    }
}

fn first_grapheme_len(text: &str) -> usize {
    bun_width::graphemes::first(text).len()
}

fn previous_grapheme(text: &str) -> usize {
    text.len() - bun_width::graphemes::last(text).len()
}

#[derive(Default)]
struct Editor {
    text: String,
    cursor: usize,
}

impl Editor {
    fn complete(&mut self, ask: suggest::Ask, row: &suggest::Suggestion) {
        self.text = suggest::apply(&self.text, ask, row);
        self.cursor = self.text.len();
    }

    fn visual_row(&self, columns: usize, backwards: bool) -> std::ops::Range<usize> {
        let width = columns.saturating_sub(1).max(1);
        let at = self.text[..self.cursor].chars().count();
        // At a soft wrap, Home and Ctrl-U look left, End looks right.
        let mut rows = crate::tui::wrap_rows(&self.text, width).into_iter();
        let row = if backwards { rows.find(|row| row.end >= at) } else { rows.rfind(|row| row.start <= at) }
            .unwrap_or(at..at);
        let byte = |n| self.text.char_indices().nth(n).map_or(self.text.len(), |(i, _)| i);
        byte(row.start)..byte(row.end)
    }

    fn control(&mut self, ch: char, columns: usize, ring: &mut Option<String>, join: bool) -> bool {
        let before = &self.text[..self.cursor];
        let after = &self.text[self.cursor..];
        match ch {
            'a' => self.cursor = before.rfind('\n').map_or(0, |i| i + 1),
            'e' => self.cursor += after.find(['\r', '\n']).unwrap_or(after.len()),
            'b' => self.key(KeyCode::Left),
            'd' => self.key(KeyCode::Delete),
            'y' => if let Some(text) = ring { self.insert(text); },
            'u' | 'w' | 'k' => {
                let range = match ch {
                    'k' => {
                        let end = match after.find(['\r', '\n']) {
                            Some(0) => first_grapheme_len(after),
                            Some(i) => i,
                            None => after.len(),
                        };
                        self.cursor..self.cursor + end
                    }
                    'w' => before.trim_end().trim_end_matches(|ch: char| !ch.is_whitespace()).len()..self.cursor,
                    _ if before.ends_with('\n') => previous_grapheme(before)..self.cursor,
                    _ => self.visual_row(columns, true).start..self.cursor,
                };
                if range.is_empty() { return false; }
                self.cursor = range.start;
                let removed = &self.text[range.clone()];
                if let Some(text) = ring.as_mut().filter(|_| join) {
                    if ch == 'k' { text.push_str(removed); } else { text.insert_str(0, removed); }
                } else {
                    *ring = Some(removed.to_owned());
                }
                self.text.drain(range);
                return true;
            }
            _ => unreachable!(),
        }
        false
    }

    fn insert(&mut self, text: &str) {
        let mut before = self.text[..self.cursor].to_string();
        before.push_str(text);
        let cursor = crate::unicode_norm::nfc(&before).len();
        before.push_str(&self.text[self.cursor..]);
        self.text = crate::unicode_norm::nfc(&before);
        let mut boundary = self.text.len();
        for_graphemes(&self.text, |index, _| {
            if index >= cursor { boundary = index; false } else { true }
        });
        self.cursor = boundary;
    }

    fn key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Left => {
                self.cursor = previous_grapheme(&self.text[..self.cursor]);
            }
            KeyCode::Right => {
                self.cursor += first_grapheme_len(&self.text[self.cursor..]);
            }
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.text.len(),
            KeyCode::Backspace if self.cursor > 0 => {
                let start = previous_grapheme(&self.text[..self.cursor]);
                self.text.drain(start..self.cursor);
                self.cursor = start;
            }
            KeyCode::Delete if self.cursor < self.text.len() => {
                let end = self.cursor + first_grapheme_len(&self.text[self.cursor..]);
                self.text.drain(self.cursor..end);
            }
            KeyCode::Char(ch) if !ch.is_control() => self.insert(&ch.to_string()),
            _ => {}
        }
    }
}

fn editor_grapheme_width(grapheme: &str) -> usize {
    grapheme.width() + grapheme.chars().filter(|ch| matches!(*ch, '\r' | '\n')).count()
}

fn editor_line_with_prefix(editor: &Editor, width: usize, prefix: &str) -> Line<'static> {
    let after = &editor.text[editor.cursor..];
    let first_len = first_grapheme_len(after);
    let (cursor, rest) = if first_len == 0 { (" ", "") } else { (&after[..first_len], &after[first_len..]) };
    let available = width.saturating_sub(prefix.width() + editor_grapheme_width(&cursor));
    let before = &editor.text[..editor.cursor];
    let mut start = 0;
    let mut used = 0;
    for_graphemes(before, |_, grapheme| { used += editor_grapheme_width(grapheme); true });
    if used > available {
        for_graphemes(before, |index, grapheme| {
            if used <= available { return false; }
            used -= editor_grapheme_width(grapheme);
            start = index + grapheme.len();
            true
        });
    }
    let remaining = width.saturating_sub(prefix.width() + used + editor_grapheme_width(&cursor));
    let mut end = 0;
    let mut columns = 0;
    for_graphemes(rest, |index, grapheme| {
        let next = columns + editor_grapheme_width(grapheme);
        if next > remaining { return false; }
        columns = next;
        end = index + grapheme.len();
        true
    });
    Line::from(vec![
        Span::raw(prefix.to_owned()), Span::raw(before[start..].replace(['\r', '\n'], " ")),
        Span::styled(cursor.replace(['\r', '\n'], " "), Style::default().add_modifier(Modifier::REVERSED)),
        Span::raw(rest[..end].replace(['\r', '\n'], " ")),
    ])
}

fn find_line(editor: &Editor, width: usize, theme: Option<&Theme>) -> Line<'static> {
    let line = editor_line_with_prefix(editor, width, "⌕ ");
    let dim = theme.map_or_else(|| Style::default().add_modifier(Modifier::DIM), Theme::dim_style);
    let accent = theme.map_or_else(Style::default, |theme| Style::default().fg(theme.suggestion));
    let mut spans = vec![Span::styled("⌕", dim), Span::raw(" ")];
    let mut offset = editor.cursor - line.spans[1].content.len();
    let mut prefixes = editor.text.match_indices(':').filter_map(|(colon, _)| {
        let start = colon.checked_sub(1)?;
        let rest = editor.text.get(start..)?;
        (filter_prefix(rest) && (start == 0 || editor.text[..start].ends_with(char::is_whitespace))).then_some(start)
    }).peekable();
    for span in line.spans.into_iter().skip(1) {
        let base = offset;
        let end = base + span.content.len();
        while offset < end {
            while prefixes.next_if(|start| *start + 2 <= offset).is_some() {}
            let start = prefixes.peek().copied().unwrap_or(end);
            let (until, style) = if start <= offset { ((start + 2).min(end), span.style.patch(accent)) }
                else { (start.min(end), span.style) };
            spans.push(Span::styled(span.content[offset - base..until - base].to_owned(), style));
            offset = until;
        }
    }
    Line::from(spans)
}

struct HelpContext<'a> {
    focused: Option<&'a ViewRow>,
    pinned: bool,
    directory: bool,
    mention: bool,
    start_and_open: bool,
    alt_open: usize,
    finished: bool,
}

fn help_items(context: &HelpContext<'_>) -> Vec<String> {
    use crate::keybindings::agents_shortcut as key;
    let mut items = Vec::new();
    if context.focused.is_some() && (context.directory || context.pinned) {
        items.push("shift+\u{2191}\u{2193} to reorder".to_string());
    }
    let rename = key("agents:rename");
    if context.focused.is_some() && !rename.is_empty() {
        items.push(format!("{rename} to rename"));
    }
    let find = key("agents:find");
    if !find.is_empty() {
        items.push(format!("{find} to find"));
    }
    let jump = jump_groups(&key("agents:previousGroup"), &key("agents:nextGroup"));
    if !jump.is_empty() {
        items.push(format!("{jump} to jump groups"));
    }
    let switch = key("agents:switchView");
    if !switch.is_empty() {
        items.push(format!("{switch} to switch views"));
    }
    items.push("ctrl+j for newline".to_string());
    if context.start_and_open {
        items.push("ctrl+enter to start and open".to_string());
    }
    if context.mention {
        items.push("@ to mention".to_string());
    }
    let pin = key("agents:togglePin");
    if context.focused.is_some() && !pin.is_empty() {
        items.push(format!("{pin} to {}", if context.pinned { "unpin" } else { "pin to top" }));
    }
    match context.alt_open {
        0 => {}
        1 => items.push("alt+1 to open".to_string()),
        count => items.push(format!("alt+1-{count} to open")),
    }
    if context.focused.is_some() {
        let verb = if context.finished { "remove" } else { "stop" };
        items.push(format!("ctrl+x to {verb}"));
    }
    items.extend(["esc to quit", "? to close"].map(String::from));
    items
}

fn jump_groups(previous: &str, next: &str) -> String {
    let shared = &previous[..previous.rfind('+').map_or(0, |at| at + 1)];
    if !previous.is_empty() && !next.is_empty() && next.starts_with(shared) {
        return format!("{previous}/{}", &next[shared.len()..]);
    }
    [previous, next].into_iter().filter(|key| !key.is_empty()).collect::<Vec<_>>().join(" and ")
}

fn help_grid(items: &[String], width: usize, dim: Style) -> Vec<Line<'static>> {
    const PADDING: usize = 2;
    const GAP: usize = 4;
    let column_width = |column: &[String]| column.iter().map(|item| item.width()).max().unwrap_or(0);
    let mut per_column = 3;
    let columns: Vec<&[String]> = loop {
        let columns: Vec<&[String]> = items.chunks(per_column).collect();
        let used = 2 * PADDING + GAP * columns.len().saturating_sub(1)
            + columns.iter().map(|column| column_width(column)).sum::<usize>();
        if used <= width || columns.len() <= 1 { break columns; }
        per_column += 1;
    };
    let rows = columns.first().map_or(0, |column| column.len());
    (0..rows).map(|row| {
        let mut spans = Vec::new();
        let mut used = 0;
        let mut start = PADDING;
        for column in &columns {
            if let Some(item) = column.get(row) {
                if start >= width { break; }
                spans.push(Span::raw(" ".repeat(start - used)));
                let item = truncate(item, width - start);
                used = start + item.width();
                spans.push(Span::styled(item, dim));
            }
            start += column_width(column) + GAP;
        }
        Line::from(spans)
    }).collect()
}

fn alt_open_rows(groups: &Groups, collapsed: &[bool], rows: &[ViewRow], origin: &str) -> Vec<usize> {
    selectable_grouped(groups, collapsed).into_iter()
        .filter_map(|item| match item {
            Selection::Row(index) if rows.get(index).is_some_and(|row| row.cwd == origin) => Some(index),
            _ => None,
        })
        .take(9)
        .collect()
}

fn reorder(groups: &Groups, collapsed: &[bool], rows: &[ViewRow], index: usize, up: bool, directory: bool) -> Option<(Vec<(String, f64)>, bool)> {
    let items = selectable_grouped(groups, collapsed);
    let at = items.iter().position(|item| *item == Selection::Row(index))?;
    let next = if up { at.checked_sub(1)? } else { at + 1 };
    let Selection::Row(other) = *items.get(next)? else { return None };
    let group = groups.row_group(index)?;
    if groups.row_group(other) != Some(group) {
        return None;
    }
    let state = !directory && !matches!(groups.keys[group], GroupKey::Pinned);
    let key = |row: &ViewRow| if state { row.state_order } else { row.order };
    let (mine, theirs) = (key(&rows[index]), key(&rows[other]));
    if mine != theirs {
        return Some((vec![(rows[index].id.clone(), theirs), (rows[other].id.clone(), mine)], state));
    }
    let mut orders: Vec<(String, f64)> = groups.members[group].iter().enumerate()
        .map(|(position, member)| (rows[*member].id.clone(), position as f64))
        .collect();
    let first = orders.iter().position(|(id, _)| *id == rows[index].id)?;
    let second = orders.iter().position(|(id, _)| *id == rows[other].id)?;
    let swapped = orders[second].1;
    orders[second].1 = orders[first].1;
    orders[first].1 = swapped;
    Some((orders, state))
}

fn rename_cursor_position(lines: &[Line<'_>]) -> Option<(usize, usize)> {
    lines.len().checked_sub(1).map(|row| (0, row))
}

fn editor_line(editor: &Editor, width: usize) -> Line<'static> {
    editor_line_with_prefix(editor, width, "❯ ")
}

fn composer_lines(editor: &Editor, width: usize, height: usize, theme: Option<&Theme>, mentions: &suggest::Mentions<'_>) -> Vec<Line<'static>> {
    let command_end = if theme.is_some() && editor.text.starts_with('/') {
        editor.text.find(char::is_whitespace).unwrap_or(editor.text.len())
    } else {
        0
    };
    let accent = theme.map_or_else(Style::default, |theme| Style::default().fg(theme.suggestion));
    if mentions.ranges.is_empty() && !editor.text.contains(['\n', '\r']) && editor.text.width() + 3 <= width {
        let mut line = editor_line(editor, width);
        let mut remaining = command_end;
        for i in 1..line.spans.len() {
            if remaining == 0 { break; }
            let span = &mut line.spans[i];
            span.style = span.style.patch(accent);
            if remaining < span.content.len() {
                let rest = span.content.to_mut().split_off(remaining);
                line.spans.insert(i + 1, Span::raw(rest));
                break;
            }
            remaining -= span.content.len();
        }
        return vec![line];
    }
    let width = width.max(1);
    let prefix = if mentions.repo_only { theme.map_or_else(Style::default, Theme::dim_style) } else { Style::default() };
    let mut lines: Vec<Vec<Span<'static>>> = vec![vec![Span::styled("❯ ", prefix)]];
    let mut ranges = mentions.ranges.iter().peekable();
    let mut col = 2usize.min(width);
    let mut cursor_line = 0;
    let mut pending_caret = false;
    let mut starts = crate::tui::wrap_rows(&format!("❯ {}", editor.text), width).into_iter().skip(1).peekable();
    let mut offset = 2;
    for_graphemes(&editor.text, |index, grapheme| {
        let soft_break = starts.peek().is_some_and(|row| row.start == offset);
        if soft_break { starts.next(); }
        offset += grapheme.chars().count();
        if grapheme == "\n" || grapheme == "\r\n" {
            if index == editor.cursor && col >= width {
                pending_caret = true;
            } else if index == editor.cursor || pending_caret {
                lines.last_mut().unwrap().push(Span::styled(" ", Style::default().add_modifier(Modifier::REVERSED)));
                cursor_line = lines.len() - 1;
                pending_caret = false;
            }
            lines.push(Vec::new());
            col = 0;
        } else {
            let columns = grapheme.width();
            if col > 0 && (soft_break || col + columns > width) {
                lines.push(Vec::new());
                col = 0;
            }
            while ranges.next_if(|span| span.end <= index).is_some() {}
            let marked = index < command_end || ranges.peek().is_some_and(|span| span.contains(&index));
            let mut style = if marked { accent } else { Style::default() };
            if index == editor.cursor || pending_caret {
                cursor_line = lines.len() - 1;
                pending_caret = false;
                style = style.add_modifier(Modifier::REVERSED);
            }
            lines.last_mut().unwrap().push(Span::styled(grapheme.to_owned(), style));
            col += columns;
        }
        true
    });
    if editor.cursor == editor.text.len() || pending_caret {
        if col >= width { lines.push(Vec::new()); }
        cursor_line = lines.len() - 1;
        lines.last_mut().unwrap().push(Span::styled(" ", Style::default().add_modifier(Modifier::REVERSED)));
    }
    let page = height.max(1);
    let start = cursor_line.saturating_add(1).saturating_sub(page);
    lines.into_iter().skip(start).take(page).map(Line::from).collect()
}

fn caret_position(lines: &[Line<'_>]) -> Option<(usize, usize)> {
    for (row, line) in lines.iter().enumerate() {
        let mut col = 0;
        for span in &line.spans {
            if span.style.add_modifier.contains(Modifier::REVERSED) {
                return Some((col, row));
            }
            col += span.content.as_ref().width();
        }
    }
    None
}
fn drawn(lines: &[Line<'_>], area: ratatui::layout::Rect) -> ratatui::buffer::Buffer {
    use ratatui::widgets::Widget;
    let mut buffer = ratatui::buffer::Buffer::empty(area);
    Paragraph::new(lines.to_vec()).render(area, &mut buffer);
    buffer
}

fn input_caret_position(lines: &[Line<'_>], empty_composer: bool) -> Option<(usize, usize)> {
    caret_position(lines).or_else(|| {
        if !empty_composer { return None; }
        lines.iter().position(|line| line.spans.first().is_some_and(|span| {
            span.content.strip_prefix("❯ ") == Some(PLACEHOLDER)
        })).map(|row| ("❯ ".width(), row))
    })
}

fn reply_lines(text: &str, width: usize) -> Vec<String> {
    if width == 0 { return Vec::new(); }
    let mut result = Vec::new();
    for line in wrap(text, width) {
        let mut part = String::new();
        let mut columns = 0;
        for_graphemes(&line, |_, grapheme| {
            let size = grapheme.width();
            if columns + size > width && !part.is_empty() {
                result.push(std::mem::take(&mut part));
                columns = 0;
            }
            if size <= width {
                part.push_str(grapheme);
                columns += size;
            }
            true
        });
        if !part.is_empty() { result.push(part); }
    }
    result
}

/// What the peek shows beyond the row: its record's questions, outputs and
/// suggested reply, its pull requests, and whether the reply is a `!` line.
#[derive(Default)]
struct PeekView<'a> {
    peek: Option<&'a peek::Peek>,
    children: &'a [crate::fleet_pr::ChildPr],
    bash: bool,
}

/// The placeholder a peek's empty reply shows (`Iu`, 350595400).
fn reply_placeholder(view: &PeekView<'_>) -> String {
    let peek = view.peek.cloned().unwrap_or_default();
    match peek.questions.first() {
        _ if view.bash => String::new(),
        Some(question) => format!("press 1-{} or type your answer", question.options.len()),
        None => match peek.suggested {
            Some(suggested) => suggested,
            None if peek.approval => "enter to open and answer".to_string(),
            None => "reply".to_string(),
        },
    }
}

fn chip_colour(colour: crate::fleet_pr::ChipColor, theme: &Theme) -> Color {
    use crate::fleet_pr::ChipColor;
    match colour {
        ChipColor::Merged => theme.tokens.merged,
        ChipColor::Inactive => theme.dim,
        ChipColor::Error => theme.error,
        ChipColor::Warning => theme.warning,
        ChipColor::Success => theme.success,
    }
}

/// One pull request row under the peek: number, title, diffstat, chips.
fn child_line(child: &crate::fleet_pr::ChildPr, inner: usize, theme: Option<&Theme>, dim: Style) -> Vec<Span<'static>> {
    use crate::fleet_pr::Tone;
    let tone = |tone: Tone, theme: &Theme| match tone {
        Tone::Success => theme.success,
        Tone::Warning => theme.warning,
        Tone::Inactive => theme.dim,
        Tone::Merged => theme.tokens.merged,
    };
    let number_style = match (child.tone, theme) {
        (Some(child_tone), Some(theme)) => Style::default().fg(tone(child_tone, theme)),
        _ => dim,
    };
    let mut trailing: Vec<Span<'static>> = Vec::new();
    if let Some((added, removed)) = child.diff.filter(|(added, removed)| added + removed > 0) {
        trailing.push(Span::raw(" "));
        if added > 0 {
            trailing.push(Span::styled(format!("+{added}"), theme.map_or_else(Style::default, |theme| Style::default().fg(theme.diff_added_word_bg))));
        }
        if added > 0 && removed > 0 {
            trailing.push(Span::raw(" "));
        }
        if removed > 0 {
            trailing.push(Span::styled(format!("-{removed}"), theme.map_or_else(Style::default, |theme| Style::default().fg(theme.diff_removed_word_bg))));
        }
    }
    if !child.chips.is_empty() {
        trailing.push(Span::raw(" "));
        for (index, (text, colour)) in child.chips.iter().enumerate() {
            if index > 0 { trailing.push(Span::raw(" ")); }
            let style = match (colour, theme) {
                (Some(colour), Some(theme)) => Style::default().fg(chip_colour(*colour, theme)),
                _ => dim,
            };
            trailing.push(Span::styled(text.clone(), style));
        }
    }
    let trailing_width: usize = trailing.iter().map(|span| span.content.as_ref().width()).sum();
    let number = child.number.map_or_else(|| "PR".to_string(), |number| format!("#{number}"));
    let mut head = number.clone();
    if !child.label.is_empty() {
        head.push(' ');
        head.push_str(&child.label);
        if child.draft { head.push_str(" (draft)"); }
    }
    let head = truncate(&head, inner.saturating_sub(trailing_width));
    let mut spans = Vec::new();
    match head.strip_prefix(number.as_str()) {
        Some(rest) => {
            spans.push(Span::styled(number.clone(), number_style));
            let label_style = if child.draft { theme.map_or(dim, |theme| Style::default().fg(theme.dim)) } else { Style::default() };
            spans.push(Span::styled(rest.to_string(), label_style));
        }
        None => spans.push(Span::styled(head.clone(), number_style)),
    }
    let used = head.width() + trailing_width;
    spans.push(Span::raw(" ".repeat(inner.saturating_sub(used))));
    spans.extend(trailing);
    spans
}

#[allow(clippy::too_many_arguments)]
fn reply_box(row: &ViewRow, editor: &Editor, width: usize, height: usize, theme: Option<&Theme>, error: &str, armed: bool, view: &PeekView<'_>) -> Vec<Line<'static>> {
    const MIN_INNER: usize = 3;
    const CHILD_ROWS: usize = 8;
    let inner = width.saturating_sub(4);
    let dim = theme.map_or_else(|| Style::default().add_modifier(Modifier::DIM), Theme::dim_style);
    let bash_colour = view.bash.then(|| theme.map_or(Color::Magenta, |theme| theme.mode));
    let border_style = match bash_colour {
        Some(colour) if theme.is_some() => Style::default().fg(colour),
        _ => Style::default().add_modifier(Modifier::DIM),
    };
    let peek = view.peek.cloned().unwrap_or_default();
    let typed = !editor.text.trim().is_empty();
    let stop = !view.bash && editor.text.trim() == "/stop";
    // An approval ask opens to be answered; typed text cannot answer it.
    let error = if peek.approval && typed && !stop { "esc then enter to open and answer" } else { error };
    let boxed = |spans: Vec<Span<'static>>| {
        let used: usize = spans.iter().map(|span| span.content.as_ref().width()).sum();
        let mut line = vec![Span::styled("│", border_style), Span::raw(" ")];
        line.extend(spans);
        line.push(Span::raw(format!("{} ", " ".repeat(inner.saturating_sub(used)))));
        line.push(Span::styled("│", border_style));
        Line::from(line)
    };
    let border = "─".repeat(width.saturating_sub(2));
    let mut body = Vec::new();
    let notes = row.needs.is_some() || row.record.safe_mode;
    let children = view.children.len().min(CHILD_ROWS);
    let more_children = view.children.len() - children;
    let fixed = 5 + usize::from(notes) + usize::from(!error.is_empty()) + children + usize::from(more_children > 0);
    if let Some(question) = peek.questions.first() {
        // `_u` (350588400): the first question, bold, then its numbered options.
        let more = (peek.questions.len() > 1).then(|| format!(" +{} more \u{b7} enter to open", peek.questions.len() - 1));
        let more_width = more.as_deref().map_or(0, str::width);
        let text = truncate(&question.text, inner.saturating_sub(more_width));
        let mut spans = vec![Span::styled(text.clone(), Style::default().add_modifier(Modifier::BOLD))];
        if let Some(more) = more {
            spans.push(Span::raw(" ".repeat(inner.saturating_sub(text.width() + more_width))));
            spans.push(Span::styled(more, dim));
        }
        body.push(boxed(spans));
        for (index, (label, description)) in question.options.iter().enumerate() {
            let number = format!("{:<3}", format!("{}.", index + 1));
            let room = inner.saturating_sub(5);
            let full = match description {
                Some(description) => format!("{label} \u{b7} {description}"),
                None => label.clone(),
            };
            let shown = truncate(&full, room);
            let mut spans = vec![Span::raw("  "), Span::styled(number, dim)];
            match shown.split_at_checked(label.len()).filter(|(head, _)| *head == label.as_str()) {
                Some((head, rest)) => {
                    spans.push(Span::raw(head.to_string()));
                    spans.push(Span::styled(rest.to_string(), dim));
                }
                None => spans.push(Span::raw(shown.clone())),
            }
            body.push(boxed(spans));
        }
    } else if row.needs.is_none() && !peek.outputs.is_empty() {
        // `output` entries, keyed when there are several.
        let key_width = if peek.outputs.len() > 1 { peek.outputs.iter().map(|(key, _)| key.width()).max().unwrap_or(0) + 2 } else { 0 };
        let budget = height.saturating_sub(fixed).max(1);
        let each = (budget / peek.outputs.len()).max(1);
        for (key, value) in &peek.outputs {
            for (index, line) in reply_lines(value, inner.saturating_sub(key_width)).into_iter().take(each).enumerate() {
                let mut spans = Vec::new();
                if key_width > 0 {
                    let label = if index == 0 { key.as_str() } else { "" };
                    spans.push(Span::styled(format!("{label:<key_width$}"), dim));
                }
                spans.push(Span::raw(line));
                body.push(boxed(spans));
            }
        }
    } else {
        let text = reply_lines(row.needs.as_deref().unwrap_or(&row.detail), inner);
        let visible = height.saturating_sub(fixed);
        // A question is dim; the detail shown instead is not.
        let text_style = if row.needs.is_some() { dim } else { Style::default() };
        for line in text.iter().take(visible) {
            body.push(boxed(vec![Span::styled(line.clone(), text_style)]));
        }
    }
    for child in &view.children[..children] {
        body.push(boxed(child_line(child, inner, theme, dim)));
    }
    if more_children > 0 {
        body.push(boxed(vec![Span::styled(format!("\u{2026} {more_children} more"), dim)]));
    }
    if notes {
        let mut parts: Vec<(String, Style)> = Vec::new();
        if row.needs.is_some() {
            let waiting = if row.state == "blocked" {
                Style::default().fg(theme.map_or(Color::LightYellow, |theme| theme.warning))
            } else {
                Style::default()
            };
            parts.push((format!("waiting {}", age_text(row.updated_age_ms)), waiting));
        }
        if row.record.safe_mode {
            parts.push(("safe mode".into(), dim));
            parts.push(("customizations are off".into(), dim));
        }
        let mut segments: Vec<(String, Style)> = Vec::new();
        for (at, part) in parts.into_iter().enumerate() {
            if at > 0 { segments.push((" \u{b7} ".into(), dim)); }
            segments.push(part);
        }
        let full: String = segments.iter().map(|(text, _)| text.as_str()).collect();
        let cut = truncate(&full, inner.saturating_sub(2));
        let mut spans = vec![Span::raw("  ")];
        let mut rest = cut.as_str();
        for (text, style) in segments {
            if rest.is_empty() { break; }
            let take = if rest.starts_with(text.as_str()) { text.len() } else {
                // The cut lands in this segment: the rest, ellipsis included, is its.
                rest.len()
            };
            spans.push(Span::styled(rest[..take].to_string(), style));
            rest = &rest[take..];
        }
        body.push(boxed(spans));
    }
    let mut tail = vec![boxed(Vec::new())];
    let mut input = editor_line(editor, inner);
    let placeholder = reply_placeholder(view);
    if editor.text.is_empty() && !placeholder.is_empty() && inner >= 2 + placeholder.width() {
        let first = first_grapheme_len(&placeholder);
        input = Line::from(vec![
            Span::raw("❯ "),
            Span::styled(placeholder[..first].to_string(), Style::default().add_modifier(Modifier::REVERSED)),
            Span::styled(placeholder[first..].to_string(), dim),
        ]);
    }
    if editor.text.trim().is_empty() {
        if let Some(prefix) = input.spans.first_mut() {
            *prefix = Span::styled("❯", dim);
        }
        input.spans.insert(1, Span::raw(" "));
    }
    // A `!` reply runs in the session's shell (`prefix: "!"`, `bashBorder`).
    if let Some(colour) = bash_colour {
        if let Some(prefix) = input.spans.first_mut() {
            let spaced = prefix.content.ends_with(' ');
            *prefix = Span::styled("!", Style::default().fg(colour));
            if spaced {
                input.spans.insert(1, Span::raw(" "));
            }
        }
    }
    tail.push(boxed(input.spans));
    if !error.is_empty() {
        let style = theme.map_or(Style::default().fg(Color::LightMagenta), |theme| Style::default().fg(theme.error)).add_modifier(Modifier::DIM);
        tail.push(boxed(vec![Span::styled(truncate(error, inner), style)]));
    }
    while body.len() + tail.len() < MIN_INNER {
        body.push(boxed(Vec::new()));
    }
    let mut lines = vec![Line::from(Span::styled(format!("╭{border}╮"), border_style))];
    lines.extend(body);
    lines.extend(tail);
    lines.push(Line::from(Span::styled(format!("╰{border}╯"), border_style)));
    // `resume` only for a failed or stopped session (`Ys`).
    let open = if resume_row(row) { "resume" } else { "open" };
    let mut items = Vec::new();
    if let Some(colour) = bash_colour {
        items.push(Span::styled("! for shell mode", Style::default().fg(colour)));
    }
    if !(peek.approval && typed && !stop) && (typed || !view.bash) {
        items.push(Span::raw(format!("enter to {}", if typed { "send" } else { open })));
    }
    items.push(Span::raw(format!("{} to close", if typed || view.bash { "esc" } else { "space" })));
    items.push(Span::raw(format!("ctrl+x to {}", if armed { "confirm" } else { "remove" })));
    lines.push(footer_line(items, width, theme));
    lines
}

enum Panel {
    Normal,
    Reply(String),
    Find(Editor),
    Rename { id: String, identity: crate::bg::JobIdentity, editor: Editor },
    Help,
}
fn draft_projection(panel: &Panel, editor: &Editor, groups: &Groups, collapsed: &[bool]) -> (String, bool) {
    let query = match panel {
        Panel::Find(query) => query.text.clone(),
        _ => editor.text.clone(),
    };
    let blocked = groups.keys.iter().position(|key| matches!(key, GroupKey::Status(0)))
        .is_some_and(|index| collapsed.get(index).copied().unwrap_or(false));
    (query, blocked)
}
fn update_saved_draft(
    saved: &mut (String, bool), dirty: &mut bool, force: bool, draft: (String, bool),
    save: impl FnOnce(&str, bool) -> std::result::Result<(), String>,
) -> std::result::Result<(), String> {
    if *dirty {
        if force || *saved != draft {
            save(&draft.0, draft.1)?;
            *saved = draft;
        }
        *dirty = false;
    }
    Ok(())
}

fn selected_style(style: Style, theme: Option<&Theme>) -> Style {
    match theme {
        Some(theme) =>
            style.fg(theme.suggestion).add_modifier(Modifier::BOLD),
        _ => style,
    }
}

struct Dispatch {
    id: String,
    draft: Editor,
    bash: bool,
    open: bool,
    task: std::thread::JoinHandle<anyhow::Result<crate::bg::LaunchOutcome>>,
}

fn finish_dispatch(task: std::thread::JoinHandle<anyhow::Result<crate::bg::LaunchOutcome>>) -> crate::bg::LaunchOutcome {
    match task.join() {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(error)) => crate::bg::LaunchOutcome::Failed(format!("{error:#}")),
        Err(_) => crate::bg::LaunchOutcome::Failed("Background session launch interrupted".into()),
    }
}

struct Opening<F> {
    id: String,
    label: String,
    task: std::thread::JoinHandle<Result<Option<F>, String>>,
}

// Only the UI thread can take over the terminal. Cancelling drops the
// prepared handoff, even if the shared service is still starting.
fn prepare_open(id: String, label: String) -> Opening<impl FnOnce() -> Result<i32, String>> {
    let job = id.clone();
    let task = std::thread::spawn(move || {
        if crate::bg::held_in_terminal(&job) {
            return Err(crate::bg::RUNNING_IN_ANOTHER_TERMINAL.to_string());
        }
        crate::bg::prepare_attach(&job, false, true)
    });
    Opening { id, label, task }
}

struct FleetTerminalGuard {
    active: bool,
    alternate: bool,
    raw: bool,
    modes: bool,
    keyboard: bool,
    modify_other_keys: bool,
    /// The window title last written, and whether titles are written at all
    /// (`CLAUDE_CODE_DISABLE_TERMINAL_TITLE`) and end in ST (kitty).
    title: Option<String>,
    titles: bool,
    kitty: bool,
}

impl FleetTerminalGuard {
    fn write_title(&mut self, text: &str) {
        if !self.titles || self.title.as_deref() == Some(text) { return; }
        use std::io::Write;
        let mut out = stdout();
        let _ = out.write_all(layout::title_sequence(text, self.kitty).as_bytes());
        let _ = out.flush();
        self.title = Some(text.to_string());
    }

    /// Hand the terminal to `run` (a session or an editor), then take it back.
    fn suspend<T>(&mut self, terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>, classic: bool, run: impl FnOnce(bool) -> T) -> Option<T> {
        let in_place = !classic && self.alternate;
        if in_place {
            self.alternate = false;
        }
        if !self.restore() { return None; }
        let result = run(in_place);
        self.active = true;
        self.raw = enable_raw_mode().is_ok();
        if !self.raw && stdout().is_terminal() { return None; }
        if !classic {
            self.alternate = true;
            if execute!(terminal.backend_mut(), EnterAlternateScreen).is_err() { return None; }
        }
        if self.enable_modes(classic).is_err() { return None; }
        let _ = terminal.hide_cursor();
        let _ = terminal.clear();
        Some(result)
    }

    fn enable_modes(&mut self, classic: bool) -> std::io::Result<()> {
        self.modes = true;
        let mut out = stdout();
        execute!(out, EnableBracketedPaste)?;
        execute!(out, crossterm::style::Print("\x1b[?2031h"))?;
        execute!(out, EnableFocusChange)?;
        if !classic {
            execute!(out, crossterm::style::Print(mouse_mode::on(mouse_mode::mode())))?;
        }
        if self.raw && out.is_terminal() {
            execute!(out, PushKeyboardEnhancementFlags(
                KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                    | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS,
            ))?;
            self.keyboard = true;
            self.modify_other_keys = true;
            execute!(out, crossterm::style::Print("\x1b[>4;2m"))?;
        }
        Ok(())
    }

    fn restore(&mut self) -> bool {
        if !self.active { return true; }
        let mut out = stdout();
        let mut restored = true;
        if self.keyboard {
            if execute!(out, PopKeyboardEnhancementFlags).is_ok() {
                self.keyboard = false;
            } else {
                restored = false;
            }
        }
        if self.modify_other_keys {
            if execute!(out, crossterm::style::Print("\x1b[>4m")).is_ok() {
                self.modify_other_keys = false;
            } else {
                restored = false;
            }
        }
        if self.modes {
            restored &= execute!(out, crossterm::style::Print(crate::tui::EXIT_MOUSE_OFF)).is_ok();
            restored &= execute!(out, DisableFocusChange).is_ok();
        }
        restored &= execute!(out, crossterm::cursor::Show).is_ok();
        if self.alternate {
            restored &= execute!(out, LeaveAlternateScreen).is_ok();
        }
        if self.modes {
            restored &= execute!(out, crossterm::style::Print("\x1b[?2031l")).is_ok();
            restored &= execute!(out, DisableBracketedPaste).is_ok();
        }
        if self.raw { restored &= disable_raw_mode().is_ok(); }
        if restored {
            self.active = false;
            self.alternate = false;
            self.raw = false;
            self.modes = false;
        }
        restored
    }

    fn attach(&mut self, terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>, classic: bool,
        opening: Opening<impl FnOnce() -> Result<i32, String>>) -> Option<Result<(), String>> {
        let attach = match opening.task.join() {
            Ok(Ok(Some(attach))) => attach,
            Ok(Ok(None)) => return Some(Ok(())),
            Ok(Err(error)) => return Some(Err(error)),
            Err(error) => std::panic::resume_unwind(error),
        };
        note_origin_opened(&opening.id);
        self.title = None;
        self.write_title(&opening.label);
        let result = self.suspend(terminal, classic, |in_place| {
            crate::daemon_client::set_view_alt_screen(in_place);
            let result = attach().map(|_| ());
            crate::daemon_client::set_view_alt_screen(false);
            result
        });
        self.title = None;
        result
    }
}

impl Drop for FleetTerminalGuard {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

static HANDOFF: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

static MODE_CHIP: std::sync::OnceLock<crate::permissions::Mode> = std::sync::OnceLock::new();

static UPDATE_FAILED: std::sync::LazyLock<std::sync::Arc<std::sync::atomic::AtomicBool>> =
    std::sync::LazyLock::new(|| std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)));
static UPDATE_INSTALLED: std::sync::LazyLock<std::sync::Arc<std::sync::atomic::AtomicBool>> =
    std::sync::LazyLock::new(|| std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)));

pub const HANDOFF_NOTICE: &str =
    "Your session moved to the background \u{b7} enter opens it \u{b7} esc returns to it \u{b7} ctrl+c twice exits";

pub fn note_handoff() {
    HANDOFF.store(true, std::sync::atomic::Ordering::Relaxed);
}

pub struct Origin {
    pub short: String,
    pub fork_session_id: String,
    pub ends_on_quit: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Fate {
    Unknown,
    Stays,
    Ends,
    Lapses,
}

struct OriginState {
    origin: Origin,
    opened_this_visit: bool,
    fate: Fate,
}

static ORIGIN: std::sync::Mutex<Option<OriginState>> = std::sync::Mutex::new(None);

pub fn note_origin(origin: Origin) {
    *ORIGIN.lock().unwrap_or_else(|error| error.into_inner()) = Some(OriginState { origin, opened_this_visit: false, fate: Fate::Unknown });
}

fn note_origin_opened(id: &str) {
    if let Some(state) = ORIGIN.lock().unwrap_or_else(|error| error.into_inner()).as_mut().filter(|state| state.origin.short == id) {
        state.opened_this_visit = true;
    }
}

fn origin_fate(ends_on_quit: bool, opened_this_visit: bool, record: Option<&serde_json::Map<String, serde_json::Value>>, host_managed: bool) -> Fate {
    use serde_json::Value;
    let Some(record) = record else { return Fate::Unknown };
    let text = |key: &str| record.get(key).and_then(Value::as_str).unwrap_or_default();
    let set = |key: &str| record.get(key).is_some_and(|value| !value.is_null() && value != &Value::Bool(false) && value.as_str() != Some(""));
    let flight = |key: &str| record.get("inFlight").and_then(|flight| flight.get(key)).and_then(Value::as_i64);
    let queued_prompt = record.get("queuedPrompt").is_some_and(|prompt| !prompt.is_null());
    if matches!(text("state"), "done" | "failed" | "stopped") && text("tempo") != "active" && !queued_prompt {
        return Fate::Unknown;
    }
    let untouched = !set("intent") && !set("name") && !set("worktreePath") && !set("pinned") && text("template") == "bg"
        && text("state") == "working" && text("tempo") == "blocked" && flight("tasks").unwrap_or(0) <= 0 && !host_managed;
    if !untouched || opened_this_visit {
        return Fate::Stays;
    }
    if ends_on_quit && text("needs") == crate::bg::NEEDS_PROMPT && !set("bridgeSessionId") && !queued_prompt && flight("tasks") == Some(0) && flight("queued") == Some(0) {
        Fate::Ends
    } else {
        Fate::Lapses
    }
}

fn refresh_origin_fate() {
    let mut guard = ORIGIN.lock().unwrap_or_else(|error| error.into_inner());
    let Some(state) = guard.as_mut() else { return };
    let record = crate::bg::job_record(&state.origin.short);
    let host_managed = crate::runtime_env::var("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST").is_ok_and(|value| !value.is_empty());
    state.fate = origin_fate(state.origin.ends_on_quit, state.opened_this_visit, record.as_ref(), host_managed);
}

fn origin_fate_now() -> Fate {
    ORIGIN.lock().unwrap_or_else(|error| error.into_inner()).as_ref().map_or(Fate::Unknown, |state| state.fate)
}

fn origin_not_kept() -> Option<String> {
    ORIGIN
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .as_ref()
        .filter(|state| matches!(state.fate, Fate::Ends | Fate::Lapses))
        .map(|state| state.origin.short.clone())
}

fn kept_running(rows: &[agentview::ViewRow], not_kept: Option<&str>) -> usize {
    rows.iter().filter(|row| Some(row.id.as_str()) != not_kept && matches!(row.state.as_str(), "blocked" | "working")).count()
}

fn retire_origin_on_quit() {
    refresh_origin_fate();
    let Some((short, session_id)) = ORIGIN
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .as_ref()
        .filter(|state| state.fate == Fate::Ends)
        .map(|state| (state.origin.short.clone(), state.origin.fork_session_id.clone()))
    else {
        return;
    };
    let outcome = crate::daemon_client::retire_if_empty(&short, &session_id);
    crate::skills::debug_log_line(&format!("[bg] retire-if-empty {short}: {outcome}"));
}

const REPLY_NOT_RUNNING: &str = "That session isn't running \u{2014} restart it first";

const REPLY_SAVED: &str = " \u{2014} your message was saved and will be sent when you next restart this session";

fn reply_unreachable() -> String {
    format!("Couldn't reach the {} \u{2014} it may be restarting. Press Enter to retry", crate::daemon_client::service_name())
}

fn send_reply(id: &str, text: &str) -> Option<String> {
    use serde_json::Value;
    let response = crate::daemon_client::reply_with_ensure(id, text, false);
    if response.get("ok").and_then(Value::as_bool) == Some(true) {
        crate::bg::reply_delivered(id, text);
        return None;
    }
    // The session took the connection but the reply failed: saving it
    // would send it twice.
    let connected = response.get("connected") == Some(&Value::Bool(true));
    let code = response.get("code").and_then(Value::as_str).unwrap_or_default();
    let saved = |queue: bool| if queue && crate::bg::queue_reply(id, text) { REPLY_SAVED } else { "" };
    let error = match code {
        "ENOJOB" => REPLY_NOT_RUNNING.to_string(),
        // A worker the roster lists whose process is gone is not running,
        // whatever happened to the service.
        "ENOCONN" if crate::bg_service::roster_lists(id) && crate::bg_service::roster_host_gone(id) == Some(true) => {
            REPLY_NOT_RUNNING.to_string()
        }
        "ENOCONN" | "ETIMEOUT" => format!("{}{}", reply_unreachable(), saved(code == "ENOCONN" && !connected)),
        _ => format!(
            "Couldn't send your message \u{2014} {}{}",
            response.get("error").and_then(Value::as_str).unwrap_or("no reply"),
            saved(!connected)
        ),
    };
    // A session that isn't running restarts with the reply as its prompt;
    // a `!` line has nothing to start with.
    if error == REPLY_NOT_RUNNING && !text.starts_with('!') {
        return crate::bg::wake_with_prompt(id, text).err();
    }
    Some(error)
}

/// `bme` → `dQe` (350627671): the draft edited in `$VISUAL` or `$EDITOR`,
/// with the one line break the editor adds on save taken off.
fn edit_draft(text: &str) -> Result<Option<String>, String> {
    use std::io::Write;
    let editor = ["VISUAL", "EDITOR"].iter()
        .find_map(|name| crate::runtime_env::var(name).ok().filter(|value| !value.trim().is_empty()))
        .ok_or_else(|| "No editor is configured. Set $EDITOR or $VISUAL.".to_string())?;
    let path = crate::temp_root::ensure()?.join(format!("claude-prompt-{}.md", uuid::Uuid::new_v4()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(&path).and_then(|mut file| file.write_all(text.as_bytes()).and_then(|()| file.sync_all()))
        .map_err(|error| error.to_string())?;
    let mut words = crate::platform::shell::editor_words(&editor).into_iter();
    let program = words.next().unwrap_or_default();
    let name = std::path::Path::new(&program).file_name().map_or_else(|| program.clone(), |name| name.to_string_lossy().into_owned());
    let status = crate::platform::command(&program).args(words).arg(&path).status();
    let content = std::fs::read_to_string(&path).ok();
    let _ = std::fs::remove_file(&path);
    let status = status.map_err(|error| format!("Couldn't open {name}: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            let signal = crate::bg_host::signal_name(signal).map_or_else(|| signal.to_string(), str::to_string);
            return Err(format!("{name} closed unexpectedly ({signal})"));
        }
    }
    if let Some(code) = status.code().filter(|code| *code != 0) {
        return Err(format!("{name} quit unexpectedly (exit code {code})"));
    }
    Ok(content.map(|mut content| {
        let newline = if content.ends_with("\r\n") { "\r\n" } else { "\n" };
        if content.ends_with(newline) && !content.ends_with(&format!("{newline}{newline}")) {
            content.truncate(content.len() - newline.len());
        }
        content
    }))
}

/// The launch defaults the footer chip names (`Gc`, 350461700): the
/// permission mode the window was handed or launched with, `--agent` (or the
/// `agent` setting), `--model` and `--effort`.
fn launch_chip(flags: &[String], launch: &defaults::Launch) -> Chip {
    let value = |flag: &str| flags.windows(2).rev().find(|pair| pair[0] == flag).map(|pair| pair[1].clone());
    let mode = MODE_CHIP.get().copied().or_else(|| {
        if flags.iter().any(|flag| flag == "--dangerously-skip-permissions") {
            Some(crate::permissions::Mode::BypassPermissions)
        } else {
            value("--permission-mode").and_then(|mode| crate::permissions::Mode::parse(&mode))
        }
    });
    let agent = value("--agent").or_else(|| crate::config::settings_sources().iter().rev()
        .find_map(|(_, source)| source.get("agent").and_then(|value| value.as_str()).filter(|agent| !agent.is_empty()).map(str::to_owned)));
    Chip { mode, agent, model: launch.model.clone(), effort: launch.effort.clone() }
}

/// The label a session's window title takes when it opens: its row's name,
/// or for a session just started, the name a fresh roster gives it.
fn row_label(rows: &[ViewRow], args: &Args, id: &str) -> String {
    rows.iter().find(|row| row.id == id).map(|row| row.name.clone())
        .or_else(|| agentview::view_rows(args).into_iter().find(|row| row.id == id).map(|row| row.name))
        .unwrap_or_default()
}

/// The handed-off session's short id, which the view treats as its origin.
pub fn origin_short() -> Option<String> {
    ORIGIN.lock().unwrap_or_else(|error| error.into_inner()).as_ref().map(|state| state.origin.short.clone())
}

/// `ah` (350614308): what Esc does on an empty composer.
#[derive(Debug, PartialEq, Eq)]
enum EscapeTo {
    /// Open the origin's row again.
    Origin(String),
    /// The origin is not on disk yet: `Still starting — try again in a moment`.
    Starting,
    Exit,
}

fn escape_to(origin: Option<String>, rows: &[ViewRow], record_exists: impl FnOnce(&str) -> bool) -> EscapeTo {
    let Some(short) = origin else { return EscapeTo::Exit };
    if rows.iter().any(|row| row.id == short) {
        EscapeTo::Origin(short)
    } else if !record_exists(&short) {
        EscapeTo::Starting
    } else {
        EscapeTo::Exit
    }
}

const STILL_STARTING: &str = "Still starting \u{2014} try again in a moment";
const ESC_AGAIN: &str = "esc again to clear";
const CLEARED: &str = "Cleared \u{b7} ctrl+y to restore";

/// The draft-clearing hints (`Zu`, `Wr`) and how long each stays.
fn hint_lifetime(hint: &str) -> Option<Duration> {
    match hint {
        ESC_AGAIN => Some(Duration::from_millis(800)),
        CLEARED => Some(Duration::from_secs(5)),
        _ => None,
    }
}

/// `Cc` (350647515): the first Esc on a draft asks again; the second puts the
/// draft on the kill ring and says how to get it back.
fn escape_draft(editor: &mut Editor, kill_ring: &mut Option<String>, shown_hint: &str) -> &'static str {
    if shown_hint == ESC_AGAIN {
        *kill_ring = Some(std::mem::take(editor).text);
        CLEARED
    } else {
        ESC_AGAIN
    }
}

pub fn run(args: &Args) -> i32 {
    crate::model_catalog::published::start(false);
    run_inner(args, None, None)
}

pub fn run_current(args: &Args, current: &str, mode: crate::permissions::Mode) -> i32 {
    crate::agentview::note_current_session(current);
    let _ = MODE_CHIP.set(mode);
    if let Some(folder) = launcher_folder(launcher_follows_session(), crate::bg::handed_folder()) {
        if let Err(error) = std::env::set_current_dir(&folder) {
            crate::skills::debug_log_line(&format!("[fleetview] the session's folder {} could not be entered: {error}", folder.display()));
        }
    }
    run_inner(args, None, crate::tui::agents_view_auto_open())
}

fn launcher_follows_session() -> bool {
    crate::config::growthbook_feature("bot_protected_tengu_mellow_kestrel") != Some(serde_json::Value::Bool(false))
}

fn launcher_folder(follows_session: bool, handed: Option<std::path::PathBuf>) -> Option<std::path::PathBuf> {
    handed.filter(|_| follows_session)
}

pub fn run_selected(args: &Args, id: &str) -> i32 {
    run_inner(args, Some(id), None)
}

fn run_inner(args: &Args, selected_id: Option<&str>, auto_open: Option<String>) -> i32 {
    let selected_id = selected_id.or(auto_open.as_deref());
    // Only the handoff view shows the updater's outcome; a plain listing must
    // not depend on how far a background check got (the screen batteries
    // compare the first frames).
    if HANDOFF.load(std::sync::atomic::Ordering::Relaxed) && tokio::runtime::Handle::try_current().is_ok() {
        crate::updater::spawn(Instant::now(), UPDATE_FAILED.clone(), UPDATE_INSTALLED.clone());
    }
    if crate::config::read_global_root().get("hasOpenedAgentsView") != Some(&serde_json::Value::Bool(true)) {
        crate::config::set_global_setting("hasOpenedAgentsView", serde_json::Value::Bool(true));
    }
    std::thread::spawn(|| {
        let _ = crate::daemon_client::ensure_up_quiet(false);
    });
    static AGENTS_LEASE: std::sync::LazyLock<crate::daemon_client::Lease> =
        std::sync::LazyLock::new(|| crate::daemon_client::lease(crate::bg_service::AGENTS_VIEW_LEASE));
    std::sync::LazyLock::force(&AGENTS_LEASE);
    let _spare_discard = crate::bg::SpareDiscard;
    let color_enabled = crate::daemon_client::claude_color_level(stdout().is_terminal()) != 0;
    let theme_name = crate::config::settings_sources().iter().rev()
        .find_map(|(_, source)| source.get("theme").and_then(|value| value.as_str()).map(str::to_owned))
        .or_else(crate::config::global_theme)
        .unwrap_or_else(|| "dark".to_owned());
    let theme = color_enabled.then(|| Theme::for_name(&theme_name));
    let selection_paint = crate::tui::selection::paint(&theme_name);
    let mut prs = crate::fleet_pr::FleetPrs::new();
    let (mut rows, mut identities) = snapshot_rows(args, &mut prs);
    let mut agent_watch = crate::notify::AgentWatch::new(&std::env::current_dir().unwrap_or_default());
    notify_agents(&mut agent_watch, args, selected_id);
    let (mut pins, pin_error) = match crate::bg::load_pins() {
        Ok(pins) => (pins, String::new()),
        Err(error) => (Vec::new(), error),
    };
    // What sessions started here run with (`dispatchDefaults` and this
    // window's `/model`, `/effort`, `/fast`), as the header names it.
    let launch = defaults::Launch {
        model: args.model.clone(),
        effort: args.worker_flags.windows(2).rev().find(|pair| pair[0] == "--effort").map(|pair| pair[1].clone()),
    };
    let chip = launch_chip(&args.worker_flags, &launch).spans(theme.as_ref());
    let motion_start = Instant::now();
    let ghostty = crate::runtime_env::var("TERM").is_ok_and(|term| term == "xterm-ghostty");
    let reduced_motion = crate::config::settings_sources().iter().rev()
        .find_map(|(_, source)| source.get("prefersReducedMotion").and_then(serde_json::Value::as_bool))
        .unwrap_or(false);
    let mut window = defaults::take_window();
    let mut model = defaults::header(&defaults::resolve(&launch, &window));
    let mut setting_picker: Option<defaults::Picker> = None;
    let classic = crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_ALTERNATE_SCREEN")
        || (crate::env_registry::env_tri("CLAUDE_CODE_NO_FLICKER").is_none()
            && crate::config::read_config_root().get("tui").and_then(|v| v.as_str()) == Some("default"));
    let mut terminal_guard = FleetTerminalGuard {
        active: true, alternate: false, raw: false, modes: false, keyboard: false, modify_other_keys: false, title: None,
        titles: crate::runtime_env::var_os("CLAUDE_CODE_DISABLE_TERMINAL_TITLE").is_none_or(|value| value.is_empty()),
        kitty: crate::daemon_client::terminal_name().as_deref() == Some("kitty"),
    };
    terminal_guard.raw = enable_raw_mode().is_ok();
    if !terminal_guard.raw && stdout().is_terminal() { return 1; }
    let mut out = stdout();
    let options = if classic {
        let (width, height) = crossterm::terminal::size().unwrap_or((80, 24));
        let counts = [
            rows.iter().filter(|row| group_of(&row.state) == 0).count(),
            rows.iter().filter(|row| group_of(&row.state) == 1).count(),
            rows.iter().filter(|row| group_of(&row.state) == 2).count(),
        ];
        let cwd = args.cwd.clone().unwrap_or_else(|| {
            std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default()
        });
        let initial_groups = Groups::new(&rows, false, &pins);
        let chrome = Chrome { chip: chip.clone(), ..Chrome::default() };
        let line_count = frame_full(&rows, counts, initial_grouped_selection(&rows, &initial_groups), &[false; 4], None,
            &model, &cwd, width as usize, height as usize, true, theme.as_ref(), &initial_groups, false, None, &chrome, &mut ListWindow::default()).len();
        TerminalOptions { viewport: Viewport::Inline(line_count.min(height as usize) as u16) }
    } else {
        terminal_guard.alternate = true;
        if execute!(out, EnterAlternateScreen).is_err() { return 1; }
        TerminalOptions { viewport: Viewport::Fullscreen }
    };
    let backend = CrosstermBackend::new(out);
    let Ok(mut terminal) = Terminal::with_options(backend, options) else {
        let _ = terminal_guard.restore();
        return 1;
    };
    if terminal_guard.enable_modes(classic).is_err() { return 1; }
    let _ = terminal.hide_cursor();
    // The first title precedes the roster, even when it has blocked rows.
    terminal_guard.write_title(&layout::window_title(0));
    let mut quit = false;
    let mut quit_by_exit = false;
    refresh_origin_fate();
    let mut next_refresh = Instant::now() + Duration::from_secs(2);
    // Focus opens on the row asked for, else the origin (`initialJobId`).
    let opening = selected_id.map(str::to_owned).or_else(origin_short);
    let mut selection = opening.as_deref().and_then(|id| rows.iter().position(|row| row.id == id).map(Selection::Row))
        .or_else(|| initial_grouped_selection(&rows, &Groups::new(&rows, false, &pins)));
    let mut pending_delete: Option<DeleteTarget> = None;
    let mut stopping = Vec::<SidecarStop>::new();
    let mut failed_removals = std::collections::HashMap::new();
    let mut collapsed = vec![false; 3];
    let mut repository = false;
    let mut editor = Editor::default();
    let mut reply_editor = Editor::default();
    let mut panel = Panel::Normal;
    let mut status = pin_error;
    let mut group_errors = false;
    let mut status_offset = 0usize;
    let mut exit_pending: Option<Instant> = None;
    let mut exit_key = "Ctrl-C";
    let mut hint = String::new();
    // When a timed hint (`esc again to clear`, `Cleared …`) goes away, and
    // the draft the second Esc or ctrl+c cleared, for ctrl+y.
    let mut hint_until: Option<Instant> = None;
    let mut kill_ring: Option<String> = None;
    let mut previous_kill = false;
    // `!` on an empty composer: the draft runs as a shell command.
    let mut bash = false;
    let mut reply_bash = false;
    // The finished section's fold, opened for this visit by enter or click.
    let mut fold_open = false;
    let mut pointer = ListPointer::default();
    let mut list_window = ListWindow::default();
    let tracking = mouse_mode::mode();
    let mut peek_data: Option<(String, peek::Peek)> = None;
    let mut text_selection = text_select::TextSelection::default();
    let mut copied_toast: Option<text_select::Toast> = None;
    // `/logout` typed here (`fleetHostLogout`): the sign-out's answer, and
    // what is written to stderr once the view has closed.
    let mut signing_out: Option<std::sync::mpsc::Receiver<Result<bool, String>>> = None;
    let mut after_exit: Option<String> = None;
    // `/login` typed here: the dialog in the list's place, and what its
    // last key settled; the terminal's focus decides its caret.
    let mut login: Option<login::Login> = None;
    let mut login_done: Option<login::Done> = None;
    let mut focused = true;
    // A bare `/resume`'s past-session picker, and when it last refused a
    // pick (`resumePickerRefusedAt`).
    let mut resume_picker: Option<resume::Picker> = None;
    let mut resume_refused: Option<Instant> = None;
    // The dispatch input's suggestions: the folder's commands and skills,
    // loaded once per folder (`mh.loadTarget`), and the highlighted row,
    // back to the first whenever the text changes.
    let mut suggestion_catalog: Option<(String, Vec<suggest::Suggestion>)> = None;
    let mut suggestion_pick = (String::new(), 0usize);
    let mut menu_pointer = suggest::Pointer::default();
    let mut draft_target: Option<String> = None;
    let draft_cwd = std::env::current_dir()
        .map(|path| path.display().to_string())
        .map_err(|error| format!("Couldn't resolve fleet draft directory: {error}"));
    let launcher = args.cwd.as_deref().or_else(|| draft_cwd.as_deref().ok()).unwrap_or_default();
    let mut target_catalog = None;
    let terminal_name = crate::daemon_client::terminal_name();
    let start_and_open = ["TMUX", "STY"].iter().all(|name| crate::runtime_env::var_os(name).is_none_or(|value| value.is_empty()))
        && crate::daemon_client::extended_keys(terminal_name.as_deref())
        && terminal_name.as_deref() != Some("windows-terminal");
    let mut saved_draft = (String::new(), false);
    let mut draft_dirty = false;
    let mut query_dirty = false;
    let mut collapse_dirty = false;
    let mut find_origin = 0;
    let mut find_restore = None;
    let mut implicit_heading = false;
    let mut opening_task = auto_open.as_deref().filter(|id| rows.iter().any(|row| row.id == *id))
        .map(|id| prepare_open(id.to_owned(), row_label(&rows, args, id)));
    let mut spare_for: Option<(String, String, Vec<String>)> = None;
    let mut dispatches: Vec<Dispatch> = Vec::new();
    let mut focus_new = None;
    while !quit {
        for dispatch in dispatches.extract_if(.., |item| item.task.is_finished()) {
            next_refresh = Instant::now();
            match finish_dispatch(dispatch.task) {
                crate::bg::LaunchOutcome::Started(id) => {
                    if dispatch.open && opening_task.is_none() && matches!(panel, Panel::Normal) && editor.text.is_empty() {
                        let label = row_label(&rows, args, &id);
                        opening_task = Some(prepare_open(id, label));
                    }
                }
                crate::bg::LaunchOutcome::Unconfirmed(id, error) => status = format!("{id}: {error}"),
                crate::bg::LaunchOutcome::Failed(reason) => {
                    status = reason;
                    if editor.text.is_empty() && !bash && matches!(panel, Panel::Normal) {
                        editor = dispatch.draft;
                        bash = dispatch.bash;
                        draft_dirty = true;
                        query_dirty = true;
                    }
                }
            }
        }
        // Search is an editable prefix, including when typed, pasted, or yanked.
        let mut entering_find = false;
        match &mut panel {
            Panel::Normal if !bash && filter_prefix(editor.text.trim_start()) => {
                panel = Panel::Find(std::mem::take(&mut editor));
                entering_find = true;
            }
            Panel::Find(query) if !filter_prefix(query.text.trim_start()) => {
                editor = std::mem::take(query);
                panel = Panel::Normal;
            }
            _ => {}
        }
        if copied_toast.as_ref().is_some_and(|toast| !toast.live(Instant::now())) {
            copied_toast = None;
        }
        if hint_until.is_some_and(|until| Instant::now() >= until) {
            hint.clear();
            hint_until = None;
        }
        if let Some(picker) = &mut resume_picker {
            picker.poll();
        }
        let settled = login_done.take()
            .or_else(|| login.as_mut().and_then(|active| active.poll(|notification| agent_watch.send(notification))));
        if let Some(done) = settled {
            login = None;
            match done {
                login::Done::Remount(text) => {
                    crate::bg::discard_spare();
                    spare_for = None;
                    hint = text.unwrap_or_default().to_string();
                }
                login::Done::Quit => {
                    quit = true;
                    continue;
                }
                login::Done::Restart => {
                    let _ = terminal_guard.restore();
                    defaults::relaunch(&window);
                }
            }
        }
        // Focus left the armed row: it is disarmed before this frame sorts,
        // so a stopped row moves to its new section at once.
        if matches!(&pending_delete, Some(target @ DeleteTarget::Row { .. }) if !target.selected(selection, &rows)) {
            pending_delete = None;
        }
        let mut groups = Groups::new(&rows, repository, &pins);
        if let Some(DeleteTarget::Row { id, held: Some(section), .. }) = &pending_delete {
            if let Some(index) = rows.iter().position(|row| &row.id == id) {
                groups.hold(index, *section);
            }
        }
        if let Panel::Find(query) = &panel {
            if entering_find {
                if !implicit_heading {
                    find_origin = selectable_grouped(&groups, &collapsed).iter()
                        .position(|item| Some(*item) == selection).unwrap_or(0);
                }
                implicit_heading = false;
                selection = None;
            }
            let terms = groups.filter(&rows, &query.text);
            let visible = match selection {
                Some(Selection::Row(index)) => groups.row_group(index).is_some(),
                Some(Selection::Group(group)) => groups.members.get(group).is_some_and(|members| !members.is_empty()),
                _ => false,
            };
            if !visible {
                selection = groups.find_home(&rows, &terms);
                find_restore = Some(if terms.name.is_some() {
                    FindRestore::Position(find_origin)
                } else if selection.is_some() {
                    FindRestore::Position(1)
                } else {
                    FindRestore::NoMatches
                });
            }
        } else if let Some(restore) = find_restore.take() {
            let items = selectable_grouped(&groups, &collapsed);
            // An empty list clamps the cursor to the first heading without
            // selecting the group for bulk actions or replacing the origin.
            selection = match restore {
                FindRestore::Position(index) => items.get(index).or_else(|| items.last()).copied(),
                FindRestore::NoMatches => {
                    implicit_heading = !items.is_empty();
                    items.first().copied()
                }
            };
        }
        if matches!(&pending_delete, Some(target @ DeleteTarget::Row { .. }) if !target.selected(selection, &rows)) {
            pending_delete = None;
        }
        let versions = if matches!(panel, Panel::Find(_)) && pending_delete.is_none() {
            match selection {
                Some(Selection::Group(group)) => groups.keys.get(group)
                    .and_then(|key| displayed_group_versions(args, &rows, &identities, key, &pins)),
                _ => None,
            }
        } else { None };
        collapsed.resize(groups.keys.len(), false);
        if !fold_open {
            let terminal_rows = terminal.size().map_or(24, |size| size.height as usize);
            groups.fold_finished(&rows, terminal_rows, &collapsed, opening.as_deref());
        }
        if let (Some(Selection::Row(index)), Some((group, at))) = (selection, groups.fold) {
            if groups.members[group].get(at..).is_some_and(|hidden| hidden.contains(&index)) {
                selection = Some(Selection::Fold(group));
            }
        }
        let draft = draft_projection(&panel, &editor, &groups, &collapsed);
        let result = update_saved_draft(&mut saved_draft, &mut draft_dirty, query_dirty || collapse_dirty, draft, |query, blocked| {
            let cwd = draft_cwd.as_ref().map_err(Clone::clone)?;
            crate::bg::save_fleet_draft(cwd, query_dirty.then_some(query), collapse_dirty.then_some(blocked))
        });
        match result {
            Ok(()) if !draft_dirty => { collapse_dirty = false; query_dirty = false; }
            Err(error) => status = error,
            _ => {}
        }
        let counts = [
            rows.iter().filter(|row| group_of(&row.state) == 0).count(),
            rows.iter().filter(|row| group_of(&row.state) == 1).count(),
            rows.iter().filter(|row| group_of(&row.state) == 2).count(),
        ];
        // `sp` (350469667): the title counts the rows awaiting input.
        terminal_guard.write_title(&layout::window_title(counts[0]));
        // The handoff notice's ` and it keeps running` / ` and ends it` reads
        // the origin's record afresh on every frame (`ih`, 350613883).
        if HANDOFF.load(std::sync::atomic::Ordering::Relaxed) {
            refresh_origin_fate();
        }
        let size = terminal.size().unwrap_or_default();
        let status_height = if classic { terminal.get_frame().area().height as usize } else { size.height as usize };
        let targets = if !bash && ((!editor.text.is_empty() && matches!(panel, Panel::Normal)) || matches!(panel, Panel::Help)) {
            target_catalog.get_or_insert_with(|| suggest::targets(std::path::Path::new(launcher), &rows)).as_slice()
        } else {
            &[]
        };
        let mentions = suggest::Mentions::parse(&editor.text, targets);
        let cwd_here = mentions.cwd.unwrap_or(launcher);
        {
            let target = std::path::Path::new(cwd_here);
            let (agent, mut flags) = args.fleet_respawn_flags(std::path::Path::new(launcher), mentions.agent);
            defaults::apply_flags(&mut flags, &window);
            if spare_for.as_ref().is_none_or(|(folder, named, used)| *folder != cwd_here || *named != agent || *used != flags) {
                crate::bg::ensure_spare(target, &agent, &flags, true);
                spare_for = Some((cwd_here.to_owned(), agent, flags));
            }
        }
        let (suggestion_ask, suggestions) = if matches!(panel, Panel::Normal) && !bash && !editor.text.is_empty() && setting_picker.is_none() {
            if suggestion_catalog.as_ref().is_none_or(|(folder, _)| *folder != cwd_here) {
                suggestion_catalog = Some((cwd_here.to_owned(), suggest::catalog(std::path::Path::new(cwd_here))));
            }
            let models = if editor.text.trim_start().get(..6).is_some_and(|head| head.eq_ignore_ascii_case("/model")) {
                defaults::models()
            } else {
                Vec::new()
            };
            suggest::matches(&editor.text, suggestion_catalog.as_ref().map_or(&[][..], |(_, rows)| rows), &models, targets, &mentions)
        } else {
            (None, Vec::new())
        };
        if suggestion_pick.0 != editor.text {
            suggestion_pick = (editor.text.clone(), 0);
        }
        let hover = menu_pointer.hovered(&suggestions);
        let picked = suggestions.get(hover.unwrap_or(suggestion_pick.1).min(suggestions.len().saturating_sub(1)));
        let mut menu = suggest::menu(&suggestions, suggestion_pick.1, hover, suggestion_ask != Some(suggest::Ask::ModelArg),
            size.width as usize, size.height as usize, theme.as_ref());
        let listed = menu.lines.len() + usize::from(!menu.lines.is_empty());
        let mut input = if !editor.text.is_empty() && matches!(panel, Panel::Normal) {
            composer_lines(&editor, size.width as usize, status_height.saturating_sub(3 + listed), theme.as_ref(), &mentions)
        } else {
            draft_target = None;
            Vec::new()
        };
        if pointer.highlight != selection || !input.is_empty() {
            pointer.highlight = None;
        }
        let displayed = draft_target.as_ref().and_then(|id| rows.iter().position(|row| &row.id == id))
            .map(Selection::Row).or(selection);
        let starting = matches!(displayed, Some(Selection::Row(index)) if dispatches.iter().any(|d| d.id == rows[index].id));
        let chrome = Chrome {
            chip: chip.clone(),
            starting,
            draft: if matches!(panel, Panel::Normal) { &editor.text } else { "" },
            bash: matches!(panel, Panel::Normal) && (bash || editor.text.trim_start().starts_with('!')),
            motion: Motion { elapsed_ms: motion_start.elapsed().as_millis(), ghostty, reduced: reduced_motion },
            hover: pointer.highlight,
            implicit_heading,
            repo_only: mentions.repo_only,
            opening: opening_task.as_ref().map(|open| open.id.as_str()),
            extra_rows: listed + input.len().saturating_sub(1),
            query: match &panel { Panel::Find(query) => Some(find_label(&query.text)), _ => None },
        };
        let mut lines = frame_full(
            &rows,
            counts,
            displayed,
            &collapsed,
            pending_delete.as_ref(),
            &model,
            cwd_here,
            size.width as usize,
            size.height as usize,
            classic,
            theme.as_ref(),
            &groups,
            repository,
            match &panel { Panel::Rename { id, editor, .. } => Some((id.as_str(), editor)), _ => None },
            &chrome,
            &mut list_window,
        );
        let len = lines.len();
        let mut above_input = if input.is_empty() { blurb_rows(&rows, size.width as usize, size.height as usize, classic) } else { 0 };
        let mut menu_top = None;
        if let Panel::Reply(id) = &panel {
            if let Some(row) = rows.iter().find(|row| &row.id == id) {
                if peek_data.as_ref().is_none_or(|(peeked, _)| peeked != id) {
                    peek_data = Some((id.clone(), peek::load(crate::bg::job_record(id).as_ref(), row.needs.is_some())));
                }
                let children = prs.child_statuses(&row.record.children);
                let view = PeekView { peek: peek_data.as_ref().map(|(_, peek)| peek), children: &children, bash: reply_bash };
                let reply = reply_box(row, &reply_editor, size.width as usize, size.height as usize, theme.as_ref(), &status,
                    matches!(&pending_delete, Some(DeleteTarget::Row { id: pending_id, .. }) if pending_id == id), &view);
                lines.truncate(len.saturating_sub(4));
                if !classic {
                    let allowed = (size.height as usize).saturating_sub(reply.len());
                    while lines.len() > allowed && lines.last().is_some_and(|line| line.spans.iter().all(|span| span.content.is_empty())) {
                        lines.pop();
                    }
                    if lines.len() > allowed {
                        lines.drain(..lines.len() - allowed);
                    }
                }
                if reply.len() > size.height as usize {
                    lines.clear();
                    let skip = reply.len().saturating_sub(size.height as usize);
                    lines.extend(reply.into_iter().skip(skip));
                } else {
                    lines.extend(reply);
                }
            }
        } else if len >= 3 {
            if let Panel::Find(query) = &panel {
                lines[len - 3] = find_line(query, size.width as usize, theme.as_ref());
            } else if !input.is_empty() {
                if let Some(prefix) = input.first_mut().and_then(|line| line.spans.first_mut()).filter(|span| chrome.bash && span.content == "❯ ") {
                    let glyph = if bash { "! " } else { "❯ " };
                    *prefix = Span::styled(glyph, Style::default().fg(theme.as_ref().map_or(Color::Magenta, |theme| theme.mode)));
                }
                let rule = input_rule(&lines).unwrap_or(len - 4);
                lines.splice(rule + 1..rule + 2, input);
                above_input += listed;
                if listed > 0 {
                    menu_top = Some(rule);
                    lines.splice(rule..rule, menu.lines.drain(..).chain([Line::raw("")]));
                }
                if !classic && lines.len() > size.height as usize {
                    let excess = lines.len() - size.height as usize;
                    lines.drain(..excess);
                    menu_top = menu_top.and_then(|top| top.checked_sub(excess));
                }
            }
            let len = lines.len();
            let exiting = exit_pending.is_some_and(|armed| armed.elapsed() < EXIT_WINDOW);
            let with_chip = |items: &[&'static str]| chip.iter().cloned().chain(items.iter().map(|item| Span::raw(*item))).collect::<Vec<_>>();
            let mode_hint = match &panel {
                _ if exiting => {
                    let running = kept_running(&rows, origin_not_kept().as_deref());
                    let keep = match running {
                        0 => String::new(),
                        1 => " \u{b7} 1 agent will keep running".to_string(),
                        count => format!(" \u{b7} {count} agents will keep running"),
                    };
                    Some(vec![Span::raw(format!("Press {exit_key} again to exit{keep}"))])
                }
                _ if pending_delete.as_ref().is_some_and(|target| target.selected(selection, &rows)) => None,
                Panel::Rename { .. } => Some(vec![Span::raw("enter to save"), Span::raw("esc to cancel")]),
                Panel::Find(_) if matches!(selection, Some(Selection::Group(_))) => Some(with_chip(&["ctrl+x to remove all", "esc to clear"])),
                Panel::Find(_) if selection.is_some() => Some(with_chip(&["enter to open", "esc to clear"])),
                Panel::Find(_) => Some(with_chip(&["esc to clear"])),
                // While suggestions show, the footer is left to the hint.
                Panel::Normal if !suggestions.is_empty() => Some(Vec::new()),
                _ => None,
            };
            if let Some(items) = mode_hint {
                lines[len - 1] = footer_line(items, size.width as usize, theme.as_ref());
            }
            let message = match &panel {
                Panel::Help => "",
                _ if exiting || pending_delete.is_some() || group_errors => "",
                _ => &status,
            };
            if matches!(panel, Panel::Help) {
                lines.pop();
                let focused = match selection {
                    Some(Selection::Row(index)) => rows.get(index),
                    _ => None,
                };
                let origin = focused.map_or_else(|| draft_cwd.clone().unwrap_or_default(), |row| row.cwd.clone());
                let context = HelpContext {
                    focused,
                    pinned: focused.is_some_and(|row| pins.contains(&row.id)),
                    directory: repository,
                    mention: !targets.is_empty(),
                    start_and_open,
                    alt_open: alt_open_rows(&groups, &collapsed, &rows, &origin).len(),
                    finished: focused.is_some_and(|row| record_finished(&row.id)),
                };
                let dim = theme.as_ref().map_or_else(|| Style::default().add_modifier(Modifier::DIM), Theme::dim_style);
                let help = help_grid(&help_items(&context), size.width as usize, dim);
                if !classic {
                    let mut excess = (lines.len() + help.len()).saturating_sub(size.height as usize);
                    let mut rule = lines.len().saturating_sub(3);
                    while excess > 0 && rule > 0 && lines[rule - 1].spans.iter().all(|span| span.content.trim().is_empty()) {
                        lines.remove(rule - 1);
                        rule -= 1;
                        excess -= 1;
                    }
                    lines.drain(..excess.min(lines.len()));
                }
                lines.extend(help);
            } else if !message.is_empty() {
                let error = theme.as_ref().map_or_else(Style::default, |theme| Style::default().fg(theme.error));
                lines[len - 1] = Line::from(vec![
                    Span::raw("  "),
                    Span::styled(truncate(message, (size.width as usize).saturating_sub(2)), error),
                ]);
            } else if !hint.is_empty() && !exiting && pending_delete.is_none() {
                lines[len - 1] = footer_line(vec![Span::raw(hint.clone())], size.width as usize, theme.as_ref());
            }
            if !matches!(panel, Panel::Help) && !status.is_empty() && group_errors {
                let (messages, start, total) = status_page(&status, size.width as usize, status_height, status_offset);
                let insert = len.saturating_sub(4);
                let count = messages.len();
                above_input += count + usize::from(total > count);
                for (offset, message) in messages.into_iter().enumerate() {
                    lines.insert(insert + offset, Line::from(message));
                }
                if total > count {
                    lines.insert(insert + count, Line::from(truncate(&format!("Errors {}–{} of {} · PgUp/PgDn", start + 1, start + count, total), size.width as usize)));
                }
                if !classic && lines.len() > size.height as usize {
                    let excess = lines.len() - size.height as usize;
                    lines.drain(..excess);
                    list_window.trim_top(excess);
                }
            } else if !matches!(panel, Panel::Help) && matches!(pending_delete, Some(DeleteTarget::Group { .. })) && !status.is_empty() {
                lines.insert(len.saturating_sub(4), Line::from(truncate(&status, size.width as usize)));
                above_input += 1;
                if !classic && lines.len() > size.height as usize {
                    lines.remove(0);
                    list_window.trim_top(1);
                }
            }
        }
        let mut toast_row = copied_toast.as_ref()
            .filter(|_| !classic && !matches!(panel, Panel::Reply(_)))
            .and_then(|_| input_rule(&lines))
            .and_then(|rule| rule.checked_sub(above_input + 1));
        if let Some(picker) = &setting_picker {
            let overlay = defaults::picker_lines(picker, size.width as usize, theme.as_ref());
            lines.truncate(lines.len().saturating_sub(overlay.len()));
            toast_row = toast_row.filter(|row| *row < lines.len());
            lines.extend(overlay);
        }
        if let Some(picker) = &resume_picker {
            let overlay = picker.lines(size.width as usize, theme.as_ref(), std::time::SystemTime::now());
            lines.truncate(lines.len().saturating_sub(overlay.len()));
            toast_row = toast_row.filter(|row| *row < lines.len());
            lines.extend(overlay);
        }
        if let Some(active) = &login {
            lines = active.lines(size.width as usize, theme.as_ref(), !classic, !focused);
            toast_row = None;
        } else if !focused {
            // The caret shows only while the terminal has focus
            // (`isTerminalFocused`).
            for span in lines.iter_mut().flat_map(|line| line.spans.iter_mut()) {
                span.style = span.style.remove_modifier(Modifier::REVERSED);
            }
        }
        if classic {
            let _ = terminal.autoresize();
            let area = terminal.get_frame().area();
            if lines.len() > area.height as usize && lines.len() < size.height as usize {
                let _ = terminal.clear();
                let _ = terminal.set_cursor_position((0, area.y));
                let options = TerminalOptions { viewport: Viewport::Inline(lines.len() as u16) };
                if let Ok(replacement) = Terminal::with_options(CrosstermBackend::new(stdout()), options) {
                    terminal = replacement;
                    let _ = terminal.hide_cursor();
                }
            }
        }
        let _ = terminal.draw(|frame_area| {
            let area = frame_area.area();
            let scroll = if classic && (lines.len() > area.height as usize || lines.len() >= size.height as usize) {
                lines.len().saturating_sub((area.height as usize).saturating_sub(1)) as u16
            } else {
                0
            };
            frame_area.render_widget(Paragraph::new(lines.clone()).scroll((scroll, 0)), area);
            if let (Some(toast), Some(row)) = (&copied_toast, toast_row) {
                let style = theme.as_ref().map_or_else(Style::default, |theme| Style::default().fg(theme.suggestion));
                toast.paint(frame_area.buffer_mut(), area.y + row as u16, style);
            }
            text_selection.paint(frame_area.buffer_mut(), selection_paint);
        });
        if login.is_none() && matches!(panel, Panel::Find(_) | Panel::Normal | Panel::Rename { .. }) {
            let caret = if matches!(panel, Panel::Rename { .. }) {
                rename_cursor_position(&lines)
            } else {
                input_caret_position(&lines, matches!(panel, Panel::Normal) && editor.text.is_empty())
            };
            if let Some((col, row)) = caret {
                let area = terminal.get_frame().area();
                let scroll = if classic && (lines.len() > area.height as usize || lines.len() >= size.height as usize) {
                    lines.len().saturating_sub((area.height as usize).saturating_sub(1))
                } else { 0 };
                if row >= scroll && row - scroll < area.height as usize && col < area.width as usize {
                    let _ = terminal.set_cursor_position((area.x + col as u16, area.y + (row - scroll) as u16));
                }
            }
        }
        let mut wait = next_refresh.saturating_duration_since(Instant::now());
        for stop in &stopping {
            for deadline in [stop.stop_deadline, stop.remove_deadline].into_iter().flatten() {
                wait = wait.min(deadline.saturating_duration_since(Instant::now()));
            }
        }
        if let Some(open) = &opening_task {
            wait = if open.task.is_finished() && !event::pending_escape_key() {
                Duration::ZERO
            } else {
                wait.min(Duration::from_millis(16))
            };
        }
        if !dispatches.is_empty() || signing_out.is_some() || login.is_some() || resume_picker.as_ref().is_some_and(resume::Picker::loading) {
            wait = wait.min(Duration::from_millis(50));
        }
        if let Some(toast) = &copied_toast {
            wait = wait.min(toast.until.saturating_duration_since(Instant::now()));
        }
        if let Some(until) = hint_until {
            wait = wait.min(until.saturating_duration_since(Instant::now()));
        }
        // A busy row's spinner turns every 120 ms.
        if !reduced_motion && rows.iter().any(|row| row.busy) {
            let into = motion_start.elapsed().as_millis() % layout::SPINNER_MS;
            wait = wait.min(Duration::from_millis((layout::SPINNER_MS - into) as u64));
        }
        if let Some(armed) = exit_pending {
            match EXIT_WINDOW.checked_sub(armed.elapsed()) {
                Some(left) if !left.is_zero() => wait = wait.min(left),
                _ => exit_pending = None,
            }
        }
        match event::poll(wait) {
            Ok(true) => match event::read() {
                Ok(Event::Key(key)) if opening_task.is_some() && key.kind == KeyEventKind::Press => {
                    if key.code == KeyCode::Esc || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL)) {
                        opening_task = None;
                        status.clear();
                    }
                }
                Ok(Event::Mouse(_) | Event::Paste(_)) if opening_task.is_some() => {}
                Ok(Event::Key(key)) if key.kind == KeyEventKind::Press => {
                    prs.note_interaction();
                    let mut key = key;
                    if key.modifiers.contains(KeyModifiers::CONTROL) {
                        if let KeyCode::Char(ch) = key.code {
                            key.code = KeyCode::Char(ch.to_ascii_lowercase());
                        }
                    }
                    let area = terminal.get_frame().area();
                    if let text_select::Key::Taken(copied) = text_selection.key(&key, || drawn(&lines, area)) {
                        if let Some(text) = copied {
                            let _ = crate::terminal_io::clipboard::copy(&text);
                            copied_toast = Some(text_select::Toast::copied(&text, Instant::now()));
                        }
                        continue;
                    }
                    if Instant::now() >= next_refresh {
                        pending_delete = None;
                    }
                    let control = key.modifiers.contains(KeyModifiers::CONTROL);
                    let join_kill = std::mem::take(&mut previous_kill);
                    if let Some(active) = &mut login {
                        login_done = active.key(key);
                        continue;
                    }
                    // A key ends a timed hint; Esc reads it first (`esc again`).
                    let shown_hint = std::mem::take(&mut hint);
                    hint_until = None;
                    if let Some(at) = resume_refused.take() {
                        if key.code == KeyCode::Enter && at.elapsed() < resume::REFUSAL_HOLD {
                            continue;
                        }
                    }
                    if let Some(picker) = &mut resume_picker {
                        match picker.key(&key, crate::bg::job_session_ids) {
                            None => {}
                            Some(resume::Key::Close) => resume_picker = None,
                            Some(resume::Key::Refused(text)) => {
                                resume_picker = None;
                                resume_refused = Some(Instant::now());
                                status = text.to_string();
                            }
                            Some(resume::Key::Pick(entry)) => {
                                resume_picker = None;
                                let launcher = std::env::current_dir().unwrap_or_default();
                                match resume::promote(&entry, &launcher) {
                                    Ok(id) => {
                                        status.clear();
                                        let label = row_label(&rows, args, &id);
                                        opening_task = Some(prepare_open(id, label));
                                    }
                                    Err(error) => status = error,
                                }
                            }
                        }
                        continue;
                    }
                    if let Some(picker) = &mut setting_picker {
                        if key.code == KeyCode::Esc || (control && key.code == KeyCode::Char('c'))
                            || key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::META) {
                            setting_picker = None;
                        } else if let Some(next) = defaults::step(picker.focus, picker.options.len(), &key) {
                            picker.focus = next;
                        } else if key.code == KeyCode::Enter {
                            let picked = picker.options.get(picker.focus).map(|(value, _)| value.clone());
                            let setting = picker.setting;
                            setting_picker = None;
                            if let Some(value) = picked {
                                hint = defaults::apply(&launch, &mut window, setting, &value);
                                model = defaults::header(&defaults::resolve(&launch, &window));
                            }
                        }
                        continue;
                    }
                    if matches!(panel, Panel::Help) {
                        match key.code {
                            KeyCode::Esc | KeyCode::Char('?') => { panel = Panel::Normal; continue; }
                            KeyCode::Char('c') if control => { panel = Panel::Normal; continue; }
                            KeyCode::Up | KeyCode::Down => {}
                            KeyCode::Char('p' | 'n') if control => {}
                            _ => panel = Panel::Normal,
                        }
                    }
                    if matches!(panel, Panel::Rename { .. }) {
                        let current = std::mem::replace(&mut panel, Panel::Normal);
                        if let Panel::Rename { id, identity, editor: mut name_editor } = current {
                            match key.code {
                                KeyCode::Esc => status.clear(),
                                KeyCode::Char('c') if control => status.clear(),
                                KeyCode::Enter => {
                                    if !name_editor.text.trim().is_empty() {
                                        let name = name_editor.text.trim().to_string();
                                        match crate::bg::rename_job_checked(&id, &identity, &name) {
                                            Ok(()) => {
                                                if let Some(row) = rows.iter_mut().find(|row| row.id == id) {
                                                    row.name = name;
                                                }
                                                status.clear();
                                                next_refresh = Instant::now();
                                            }
                                            Err(error) => {
                                                status = error;
                                                panel = Panel::Rename { id, identity, editor: name_editor };
                                            }
                                        }
                                    } else {
                                        status.clear();
                                    }
                                }
                                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                                    name_editor = Editor::default();
                                    panel = Panel::Rename { id, identity, editor: name_editor };
                                }
                                code => {
                                    if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
                                        name_editor.key(code);
                                        status.clear();
                                    }
                                    panel = Panel::Rename { id, identity, editor: name_editor };
                                }
                            }
                        }
                        pending_delete = None;
                        continue;
                    }
                    if let Some(text) = event::buffered_text(&key) {
                        pending_delete = None;
                        status.clear();
                        match &mut panel {
                            Panel::Reply(_) => {
                                if !reply_bash && reply_editor.text.is_empty() && text.starts_with('!') {
                                    reply_bash = true;
                                    reply_editor.insert(&text[1..]);
                                } else {
                                    reply_editor.insert(&text);
                                }
                                continue;
                            }
                            Panel::Find(query) => {
                                query.insert(&text);
                                if filter_prefix(query.text.trim_start()) { selection = None; }
                            }
                            _ => editor.insert(&text),
                        }
                        draft_dirty = true;
                        query_dirty = true;
                        continue;
                    }
                    if key.code == KeyCode::Char('c') && control {
                        if matches!(panel, Panel::Find(_)) || !editor.text.is_empty() {
                            if matches!(panel, Panel::Find(_)) {
                                panel = Panel::Normal;
                                if selection.is_none() {
                                    selection = initial_grouped_selection(&rows, &Groups::new(&rows, repository, &pins));
                                }
                            }
                            // `clearDraft` (350639399): the draft goes to the kill ring.
                            if !editor.text.is_empty() {
                                kill_ring = Some(std::mem::take(&mut editor).text);
                                hint = CLEARED.to_string();
                                hint_until = hint_lifetime(CLEARED).map(|life| Instant::now() + life);
                            }
                            editor = Editor::default();
                            draft_dirty = true; query_dirty = true;
                        }
                        bash = false;
                        exit_key = "Ctrl-C";
                        if exit_pending.is_some_and(|armed| armed.elapsed() <= EXIT_WINDOW) {
                            quit = true;
                            quit_by_exit = true;
                        } else {
                            exit_pending = Some(Instant::now());
                        }
                        continue;
                    }
                    if key.code == KeyCode::Char('d') && control {
                        let empty = match &panel {
                            Panel::Find(query) => query.text.is_empty(),
                            _ => editor.text.is_empty(),
                        };
                        if empty {
                            bash = false;
                            exit_key = "Ctrl-D";
                            if exit_pending.is_some_and(|armed| armed.elapsed() <= EXIT_WINDOW) {
                                quit = true;
                                quit_by_exit = true;
                            } else {
                                exit_pending = Some(Instant::now());
                            }
                            continue;
                        }
                    }
                    if let KeyCode::Char(ch @ ('a' | 'b' | 'd' | 'e' | 'k' | 'u' | 'w' | 'y')) = key.code {
                        if control && matches!(panel, Panel::Normal | Panel::Find(_)) && crate::keybindings::agents_action(&key).is_none() {
                            let finding = matches!(panel, Panel::Find(_));
                            let input = if let Panel::Find(query) = &mut panel { query } else { &mut editor };
                            let len = input.text.len();
                            previous_kill = input.control(ch, size.width as usize, &mut kill_ring, join_kill);
                            if input.text.len() != len {
                                draft_dirty = true;
                                query_dirty = true;
                                if finding && filter_prefix(input.text.trim_start()) { selection = None; }
                            }
                            pending_delete = None;
                            status.clear();
                            continue;
                        }
                    }
                    if let Panel::Find(query) = &mut panel {
                        if !(key.code == KeyCode::Char('x') && control) && key.code != KeyCode::Esc {
                            pending_delete = None;
                        }
                        if key.code == KeyCode::Esc {
                            draft_dirty = true; query_dirty = true;
                            panel = Panel::Normal;
                            editor = Editor::default();
                            if selection.is_none() {
                                selection = initial_grouped_selection(&rows, &Groups::new(&rows, repository, &pins));
                            }
                            status.clear();
                            continue;
                        }
                        if crate::keybindings::agents_action(&key) == Some("agents:find") {
                            draft_dirty = true; query_dirty = true;
                            if find_label(&query.text).len() != query.text.len() {
                                query.text.drain(..2);
                                query.cursor = query.cursor.saturating_sub(2);
                            }
                            status.clear();
                            continue;
                        }
                        if key.code == KeyCode::Enter && matches!(selection, Some(Selection::Group(_))) {
                            continue;
                        }
                        if !matches!(key.code, KeyCode::Up | KeyCode::Down | KeyCode::Enter | KeyCode::Home | KeyCode::End | KeyCode::PageUp | KeyCode::PageDown)
                            && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
                            let len = query.text.len();
                            query.key(key.code);
                            if query.text.len() != len {
                                if filter_prefix(query.text.trim_start()) { selection = None; }
                                draft_dirty = true;
                                query_dirty = true;
                            }
                            status.clear();
                            continue;
                        }
                    }
                    if group_errors && !status.is_empty() && matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
                        pending_delete = None;
                        let page_size = status_height.saturating_sub(6).max(1);
                        status_offset = if key.code == KeyCode::PageUp {
                            status_offset.saturating_sub(page_size)
                        } else {
                            status_offset.saturating_add(page_size)
                        };
                        let (_, start, _) = status_page(&status, size.width as usize, status_height, status_offset);
                        status_offset = start;
                        continue;
                    }
                    let delete_key = key.code == KeyCode::Char('x') && key.modifiers.contains(KeyModifiers::CONTROL);
                    if delete_key {
                        if implicit_heading || starting { continue; }
                        if let Some(Selection::Row(index)) = selection {
                            group_errors = false;
                            let id = rows[index].id.clone();
                            if matches!(&panel, Panel::Reply(reply_id) if reply_id != &id) {
                                pending_delete = None;
                                continue;
                            }
                            status.clear();
                            if confirm_delete(&mut pending_delete, &id) {
                                let result = if let Some(stop) = stopping.iter_mut().find(|stop| stop.id == id) {
                                    stop.remove_deadline = Some(Instant::now() + crate::bg::SIDECAR_WAIT);
                                    Ok(())
                                } else {
                                    crate::bg::remove_job(&id)
                                };
                                match result {
                                    Ok(()) => {
                                        let position = selectable_grouped(&groups, &collapsed).iter()
                                            .position(|item| *item == Selection::Row(index));
                                        rows.remove(index);
                                        let next = Groups::new(&rows, repository, &pins);
                                        collapsed = remap_collapsed(&groups, &next, &collapsed);
                                        let items = selectable_grouped(&next, &collapsed);
                                        selection = position.and_then(|position| items.get(position).or_else(|| items.last())).copied();
                                        panel = Panel::Normal;
                                        reply_editor = Editor::default();
                                        next_refresh = Instant::now();
                                    }
                                    Err(error) => status = format!("Couldn't remove \u{2014} {error}"),
                                }
                            } else {
                                if rows[index].record.unhosted_session {
                                    let result = identities.get(&id).and_then(Option::as_ref)
                                        .ok_or_else(|| "the job has changed".to_string())
                                        .and_then(|identity| SidecarStop::start(&id, identity, false));
                                    match result {
                                        Ok(stop) => {
                                            stopping.push(stop);
                                            pending_delete = Some(DeleteTarget::Row { id, just_killed: false, held: None });
                                            next_refresh = Instant::now() + Duration::from_secs(2);
                                        }
                                        Err(reason) => status = format!("Couldn't stop — {reason}"),
                                    }
                                    continue;
                                }
                                let active = !record_finished(&id);
                                let held = (active && !repository && !pins.contains(&id)).then(|| section(&rows[index]));
                                let just_killed = match crate::bg::stop_job(&id) {
                                    Ok(()) => {
                                        if active {
                                            rows[index].state = "stopped".into();
                                            rows[index].detail = "stopped".into();
                                            rows[index].needs = None;
                                        }
                                        active
                                    }
                                    Err(error) => {
                                        status = format!("Couldn't stop \u{2014} {error}");
                                        false
                                    }
                                };
                                let held = held.filter(|_| just_killed);
                                pending_delete = Some(DeleteTarget::Row { id, just_killed, held });
                                next_refresh = Instant::now() + Duration::from_secs(2);
                            }
                        } else if let (Some(Selection::Group(group)), Panel::Normal | Panel::Find(_)) = (selection, &panel) {
                            status.clear();
                            let Some(group_key) = groups.keys.get(group) else {
                                pending_delete = None;
                                continue;
                            };
                            group_errors = true;
                            status_offset = 0;
                            if let Some(DeleteTarget::Group { group: pending_group, members, valid, deferred_stop }) = pending_delete.take() {
                                let current = agentview::view_rows(args);
                                if pending_group != group || !valid || crate::bg::load_pins().as_ref() != Ok(&pins)
                                    || !grouped_members_match(group_key, &members, &current, &pins)
                                    || members.iter().any(|member| member.identity.as_ref().is_none_or(|identity| crate::bg::job_identity(&member.id).as_ref() != Some(identity))) {
                                    status = "Group changed; removal cancelled".into();
                                } else {
                                    let (removed, errors) = if deferred_stop {
                                        group_evict(&members, &panel, |member, removed| {
                                            let remaining: Vec<_> = members.iter().filter(|item| !removed.contains(&item.id)).cloned().collect();
                                            let unchanged = crate::bg::load_pins().as_ref() == Ok(&pins)
                                                && grouped_members_match(group_key, &remaining, &agentview::view_rows(args), &pins)
                                                && remaining.iter().all(|item| item.identity.as_ref().is_some_and(|identity|
                                                    crate::bg::job_identity(&item.id).as_ref() == Some(identity))
                                                    && item.version.as_ref().is_some_and(|version|
                                                        crate::bg::job_version(&item.id).as_ref() == Some(version)));
                                            if !unchanged { return Err("Group changed; removal cancelled".into()); }
                                            match (&member.identity, &member.version) {
                                                (Some(identity), Some(version)) => crate::bg::guarded_evict_job(&member.id, identity, version),
                                                _ => Err("Group changed; removal cancelled".into()),
                                            }
                                        })
                                    } else {
                                    group_remove(&members, |member, removed| {
                                        let remaining: Vec<_> = members.iter().filter(|item| !removed.contains(&item.id)).cloned().collect();
                                        let unchanged = || crate::bg::load_pins().as_ref() == Ok(&pins)
                                            && grouped_members_match(group_key, &remaining, &agentview::view_rows(args), &pins)
                                            && remaining.iter().all(|item| item.identity.as_ref().is_some_and(|identity|
                                                crate::bg::job_identity(&item.id).as_ref() == Some(identity))
                                                && item.status.as_ref().is_some_and(|status|
                                                    crate::bg::job_status(&item.id).as_ref() == Some(status))
                                                && item.version.as_ref().is_none_or(|version|
                                                    crate::bg::job_version(&item.id).as_ref() == Some(version)));
                                        if current.iter().any(|row| row.id == member.id && row.record.unhosted_session) {
                                            if !unchanged() { return Err(crate::bg::RemoveError::Changed("Group changed; removal cancelled".into())); }
                                            let identity = member.identity.as_ref().ok_or_else(|| crate::bg::RemoveError::Changed("Group changed; removal cancelled".into()))?;
                                            stopping.push(SidecarStop::start(&member.id, identity, true)?);
                                            return Ok(());
                                        }
                                        crate::bg::remove_job_checked(&member.id, member.identity.as_ref(), member.status.as_ref(), Some(&unchanged))
                                    })
                                    };
                                    let position = selection.and_then(|selected| selectable_grouped(&groups, &collapsed).iter()
                                        .position(|item| *item == selected));
                                    rows.retain(|row| !removed.contains(&row.id));
                                    if !removed.is_empty() {
                                        let next = Groups::new(&rows, repository, &pins);
                                        collapsed = remap_collapsed(&groups, &next, &collapsed);
                                        // As after a row delete, focus keeps its screen
                                        // position, clamped to the last item (`clampFocus`).
                                        let items = selectable_grouped(&next, &collapsed);
                                        selection = position.and_then(|position| items.get(position).or_else(|| items.last())).copied();
                                        next_refresh = Instant::now();
                                    }
                                    if deferred_stop { next_refresh = Instant::now(); }
                                    status = if deferred_stop && !removed.is_empty() && !errors.is_empty() {
                                        format!("Removed {} session(s); {}", removed.len(), errors.join("\n"))
                                    } else { errors.join("\n") };
                                    if deferred_stop && removed.is_empty() && errors.len() == 1 { group_errors = false; }
                                }
                            } else {
                                let deferred_stop = matches!(panel, Panel::Find(_));
                                let mut members: Vec<DeleteMember> = rows.iter().enumerate()
                                    .filter(|(_, row)| group_key_matches(group_key, row, &pins))
                                    .map(|(index, row)| {
                                        let version = if deferred_stop { versions.as_ref().and_then(|versions| versions.get(&row.id)).cloned() } else { None };
                                        DeleteMember { id: row.id.clone(), identity: identities.get(&row.id).cloned().flatten(),
                                            state: row.state.clone(), status: version.as_ref().map(|version| version.status.clone()), version,
                                            action_eligible: !deferred_stop || groups.members[group].contains(&index) }
                                    })
                                    .collect();
                                let before_stop = agentview::view_rows(args);
                                let mut valid = crate::bg::load_pins().as_ref() == Ok(&pins)
                                    && grouped_members_match(group_key, &members, &before_stop, &pins)
                                    && members.iter().all(|member| member.identity.as_ref().is_some_and(|identity|
                                        crate::bg::job_identity(&member.id).as_ref() == Some(identity)));
                                valid &= !deferred_stop || members.iter().all(|member| member.version.as_ref().is_some_and(|version|
                                    crate::bg::job_version(&member.id).as_ref() == Some(version)));
                                let (stopped, errors) = if deferred_stop && valid {
                                    (Vec::new(), Vec::new())
                                } else if valid {
                                    group_action(&members, |member| {
                                        if before_stop.iter().any(|row| row.id == member.id && row.record.unhosted_session) {
                                            return Ok(());
                                        }
                                        match &member.identity {
                                            Some(identity) => crate::bg::stop_job_checked(&member.id, Some(identity), None, None, None).map(|_| ()),
                                            None => Err(format!("Cannot stop {}: the job record is missing.", member.id)),
                                        }
                                    })
                                } else {
                                    (Vec::new(), vec!["Group changed; removal cancelled".into()])
                                };
                                valid &= members.iter().all(|member| member.identity.is_some());
                                status = errors.join("\n");
                                let current = agentview::view_rows(args);
                                valid &= current.iter()
                                    .filter(|row| group_key_matches(group_key, row, &pins))
                                    .all(|row| members.iter().any(|member| member.id == row.id));
                                for member in &mut members {
                                    match current.iter().find(|row| row.id == member.id) {
                                        Some(row) if row.state == member.state
                                            || (stopped.contains(&member.id) && row.state == "stopped") => {
                                                member.state = row.state.clone();
                                            }
                                        _ => valid = false,
                                    }
                                    if !deferred_stop {
                                        member.status = crate::bg::job_status(&member.id);
                                    }
                                    valid &= member.status.is_some();
                                }
                                if deferred_stop && !valid {
                                    if status.is_empty() { status = "Group changed; removal cancelled".into(); }
                                    continue;
                                }
                                pending_delete = Some(DeleteTarget::Group { group, members, valid, deferred_stop });
                                next_refresh = Instant::now() + Duration::from_secs(2);
                            }
                        } else {
                            pending_delete = None;
                        }
                        continue;
                    }
                    let dismissing = key.code == KeyCode::Esc && pending_delete.is_some() && matches!(panel, Panel::Normal) && editor.text.is_empty();
                    if dismissing || matches!(pending_delete, Some(DeleteTarget::Group { .. })) {
                        pending_delete = None;
                    }
                    if dismissing {
                        continue;
                    }
                    if let Panel::Reply(id) = &panel {
                        let typed = !reply_editor.text.is_empty();
                        let peek = peek_data.as_ref().filter(|(peeked, _)| peeked == id).map(|(_, peek)| peek.clone()).unwrap_or_default();
                        let plain = !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
                        match key.code {
                            KeyCode::Up | KeyCode::Down => {
                                let jobs: Vec<usize> = selectable_grouped(&groups, &collapsed).into_iter()
                                    .filter_map(|item| match item { Selection::Row(index) => Some(index), _ => None })
                                    .collect();
                                if let Some(position) = jobs.iter().position(|index| &rows[*index].id == id) {
                                    let step = if key.code == KeyCode::Up { jobs.len() - 1 } else { 1 };
                                    let next = jobs[(position + step) % jobs.len()];
                                    selection = Some(Selection::Row(next));
                                    panel = Panel::Reply(rows[next].id.clone());
                                    reply_bash = false;
                                    status.clear();
                                }
                            }
                            KeyCode::Esc => { panel = Panel::Normal; reply_bash = false; }
                            KeyCode::Char(' ') if !typed && !reply_bash => panel = Panel::Normal,
                            // `!` on an empty reply makes it a shell line; Backspace
                            // on an empty one leaves shell mode.
                            KeyCode::Char('!') if !typed && !reply_bash && plain => reply_bash = true,
                            KeyCode::Backspace if !typed && reply_bash => reply_bash = false,
                            // A digit picks that option of the question (`Eg`).
                            KeyCode::Char(digit @ '1'..='9') if !typed && !reply_bash && plain && peek.questions.first()
                                .is_some_and(|question| question.options.len() > digit as usize - '1' as usize) => {
                                let label = &peek.questions[0].options[digit as usize - '1' as usize].0;
                                let text = if label.trim_start().starts_with(['!', '/']) { format!(" {label}") } else { label.clone() };
                                reply_editor = Editor { cursor: text.len(), text };
                                status.clear();
                            }
                            // Tab takes the suggested reply (`onTabOnEmpty`).
                            KeyCode::Tab if !typed && !reply_bash => {
                                if let Some(suggested) = peek.suggested.clone() {
                                    reply_editor = Editor { cursor: suggested.len(), text: suggested };
                                }
                            }
                            KeyCode::Enter | KeyCode::Right if !reply_bash && reply_editor.text.trim().is_empty() && (key.code == KeyCode::Enter || !typed) => {
                                let id = id.clone();
                                panel = Panel::Normal;
                                let label = row_label(&rows, args, &id);
                                status.clear();
                                opening_task = Some(prepare_open(id, label));
                            }
                            KeyCode::Enter if reply_editor.text.trim().is_empty() => {}
                            // An approval ask is answered in the session, not here.
                            KeyCode::Enter if peek.approval && !(!reply_bash && reply_editor.text.trim() == "/stop") => {}
                            KeyCode::Enter => {
                                let text = if reply_bash { format!("!{}", reply_editor.text.trim()) } else { reply_editor.text.clone() };
                                match send_reply(id, &text) {
                                    None => {
                                        reply_editor = Editor::default();
                                        reply_bash = false;
                                        status.clear();
                                        next_refresh = Instant::now();
                                    }
                                    Some(error) => status = error,
                                }
                            }
                            code if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
                                status.clear();
                                reply_editor.key(code);
                            }
                            _ => {}
                        }
                        continue;
                    }
                    if key.code == KeyCode::Char('?') && editor.text.is_empty() && !bash && matches!(panel, Panel::Normal) {
                        panel = Panel::Help;
                        continue;
                    }
                    if key.code == KeyCode::Char(' ') && editor.text.is_empty() && !bash && matches!(panel, Panel::Normal) {
                        if let Some(Selection::Row(index)) = selection {
                            panel = Panel::Reply(rows[index].id.clone());
                            reply_editor = Editor::default();
                            reply_bash = false;
                            peek_data = None;
                            status.clear();
                        }
                        if selection.is_some() { continue; }
                    }
                    let agents = crate::keybindings::agents_action(&key);
                    let plain = !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
                    let normal = matches!(panel, Panel::Normal);
                    match key.code {
                        // `!` on an empty composer runs the draft in a shell
                        // (`FJt()`, 350633584); Backspace on an empty one leaves.
                        KeyCode::Char('!') if normal && plain && !bash && editor.text.is_empty() => {
                            bash = true;
                            status.clear();
                        }
                        KeyCode::Backspace if normal && bash && editor.text.is_empty() => bash = false,
                        KeyCode::Home | KeyCode::End if normal && !editor.text.is_empty() => {
                            let row = editor.visual_row(size.width as usize, key.code == KeyCode::Home);
                            editor.cursor = if key.code == KeyCode::Home { row.start } else { row.end };
                        }
                        // Home/End/PageUp/PageDown move through the list, a page
                        // being the screen less six rows (350630489).
                        KeyCode::Home | KeyCode::End | KeyCode::PageUp | KeyCode::PageDown
                            if (normal || matches!(panel, Panel::Find(_))) && suggestions.is_empty() && editor.text.is_empty() => {
                            let items = selectable_grouped(&groups, &collapsed);
                            if !items.is_empty() {
                                let page = (size.height as usize).saturating_sub(6).max(1);
                                let at = selection.and_then(|selected| items.iter().position(|item| *item == selected)).unwrap_or(0);
                                let next = match key.code {
                                    KeyCode::Home => 0,
                                    KeyCode::End => items.len() - 1,
                                    KeyCode::PageUp => at.saturating_sub(page),
                                    _ => (at + page).min(items.len() - 1),
                                };
                                selection = Some(items[next]);
                                find_restore = None;
                                implicit_heading = false;
                            }
                        }
                        _ if normal && crate::keybindings::action(&key, &["Chat"]).as_deref() == Some("chat:externalEditor") => {
                            let text = editor.text.clone();
                            match terminal_guard.suspend(&mut terminal, classic, |_| edit_draft(&text)) {
                                None => return 1,
                                Some(Ok(Some(content))) if content != editor.text => {
                                    editor = Editor { cursor: content.len(), text: content };
                                    draft_dirty = true; query_dirty = true;
                                    status.clear();
                                }
                                Some(Ok(_)) => {}
                                Some(Err(error)) => status = error,
                            }
                        }
                        KeyCode::Up | KeyCode::Down if !suggestions.is_empty() && !key.modifiers.contains(KeyModifiers::SHIFT) => {
                            menu_pointer.navigate();
                            let last = suggestions.len() - 1;
                            let at = suggestion_pick.1.min(last);
                            suggestion_pick.1 = if key.code == KeyCode::Up { at.saturating_sub(1) } else { (at + 1).min(last) };
                        }
                        KeyCode::Char(letter @ ('p' | 'n')) if control && !suggestions.is_empty() => {
                            menu_pointer.navigate();
                            let last = suggestions.len() - 1;
                            let at = suggestion_pick.1.min(last);
                            suggestion_pick.1 = if letter == 'p' { at.saturating_sub(1) } else { (at + 1).min(last) };
                        }
                        KeyCode::Tab if !suggestions.is_empty() => {
                            if let (Some(ask), Some(row)) = (suggestion_ask, picked) {
                                editor.complete(ask, row);
                                draft_dirty = true; query_dirty = true;
                                status.clear();
                            }
                        }
                        // `Cc`: the first Esc on a draft asks again, the second
                        // clears it to the kill ring.
                        KeyCode::Esc if !editor.text.is_empty() => {
                            hint = escape_draft(&mut editor, &mut kill_ring, &shown_hint).to_string();
                            hint_until = hint_lifetime(&hint).map(|life| Instant::now() + life);
                            if editor.text.is_empty() { draft_dirty = true; query_dirty = true; }
                            status.clear();
                        }
                        KeyCode::Esc if bash => bash = false,
                        KeyCode::Esc if shown_hint == CLEARED => {}
                        // `ah` (350614308): back to the session the view was
                        // handed, else quit.
                        KeyCode::Esc => match escape_to(origin_short(), &rows, |short| crate::bg::job_record(short).is_some()) {
                            EscapeTo::Origin(id) => {
                                let label = row_label(&rows, args, &id);
                                status.clear();
                                opening_task = Some(prepare_open(id, label));
                            }
                            EscapeTo::Starting => status = STILL_STARTING.to_string(),
                            EscapeTo::Exit => quit = true,
                        },
                        KeyCode::Right | KeyCode::Enter if starting && editor.text.is_empty() && matches!(panel, Panel::Normal) => {}
                        KeyCode::Right if editor.text.is_empty() && !bash && matches!(panel, Panel::Normal) && !key.modifiers.contains(KeyModifiers::SHIFT) => {
                            if let Some(Selection::Row(index)) = selection {
                                let id = rows[index].id.clone();
                                let label = rows[index].name.clone();
                                status.clear();
                                opening_task = Some(prepare_open(id, label));
                            }
                        }
                        KeyCode::Char(digit @ '1'..='9') if key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::META | KeyModifiers::SUPER) => {
                            let origin = match selection {
                                Some(Selection::Row(index)) => rows[index].cwd.clone(),
                                _ => draft_cwd.clone().unwrap_or_default(),
                            };
                            let openable = alt_open_rows(&groups, &collapsed, &rows, &origin);
                            if let Some(&index) = openable.get(digit as usize - '1' as usize) {
                                let id = rows[index].id.clone();
                                if dispatches.iter().any(|d| d.id == id) { continue; }
                                let label = rows[index].name.clone();
                                status.clear();
                                opening_task = Some(prepare_open(id, label));
                            }
                        }
                        _ if agents == Some("agents:find") && matches!(panel, Panel::Normal) => {
                            draft_dirty = true; query_dirty = true;
                            editor.text.insert_str(0, "n:");
                            editor.cursor += 2;
                            status.clear();
                            group_errors = false;
                            continue;
                        }
                        _ if agents == Some("agents:rename") && matches!(panel, Panel::Normal) => {
                            if let Some(Selection::Row(index)) = selection {
                                let row = &rows[index];
                                if let Some(identity) = identities.get(&row.id).cloned().flatten() {
                                    let name = crate::bg::job_record(&row.id)
                                        .and_then(|record| record.get("name").and_then(|name| name.as_str()).map(str::to_owned))
                                        .map(|name| name.split_whitespace().collect::<Vec<_>>().join(" "))
                                        .unwrap_or_default();
                                    panel = Panel::Rename { id: row.id.clone(), identity,
                                        editor: Editor { cursor: name.len(), text: name } };
                                    status.clear();
                                    group_errors = false;
                                } else {
                                    status = format!("Cannot rename {}: the job record changed or is missing.", row.id);
                                }
                            }
                            continue;
                        }
                        KeyCode::Char('j') if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(panel, Panel::Normal) => {
                            editor.insert("\n");
                            draft_dirty = true; query_dirty = true;
                            status.clear();
                            continue;
                        }
                        _ if agents == Some("agents:togglePin") => {
                            if let Some(Selection::Row(index)) = selection {
                                let Some(identity) = identities.get(&rows[index].id).and_then(|identity| identity.as_ref()) else {
                                    status = format!("Cannot pin {}: the job record changed or is missing.", rows[index].id);
                                    continue;
                                };
                                match crate::bg::toggle_pin_checked(&rows[index].id, identity) {
                                    Ok(updated) => {
                                        let before = draft_projection(&panel, &editor, &groups, &collapsed);
                                        let next = Groups::new(&rows, repository, &updated);
                                        collapsed = remap_collapsed(&groups, &next, &collapsed);
                                        if let Some(group) = next.row_group(index) { collapsed[group] = false; }
                                        if before.1 != draft_projection(&panel, &editor, &next, &collapsed).1 {
                                            draft_dirty = true;
                                            collapse_dirty = true;
                                        }
                                        pins = updated;
                                        status.clear();
                                    }
                                    Err(error) => status = error,
                                }
                            }
                            continue;
                        }
                        _ if agents == Some("agents:switchView") => {
                            let before = draft_projection(&panel, &editor, &groups, &collapsed);
                            let anchor = match selection {
                                Some(Selection::Row(index)) => Some((index, false)),
                                Some(Selection::Group(group) | Selection::Fold(group)) => groups.members.get(group)
                                    .and_then(|members| members.first()).copied().map(|index| (index, true)),
                                None => None,
                            };
                            repository = !repository;
                            pending_delete = None;
                            let next = Groups::new(&rows, repository, &pins);
                            collapsed = vec![false; next.keys.len()];
                            if before.1 != draft_projection(&panel, &editor, &next, &collapsed).1 {
                                draft_dirty = true;
                                collapse_dirty = true;
                            }
                            selection = anchor.and_then(|(index, header)| {
                                if header { next.row_group(index).map(Selection::Group) }
                                else { Some(Selection::Row(index)) }
                            });
                            continue;
                        }
                        KeyCode::Up | KeyCode::Down if key.modifiers.contains(KeyModifiers::SHIFT) => {
                            let moved = match selection {
                                Some(Selection::Row(index)) => reorder(&groups, &collapsed, &rows, index, key.code == KeyCode::Up, repository),
                                _ => None,
                            };
                            if let Some((orders, state)) = moved {
                                status.clear();
                                if let Err(error) = crate::bg::write_sort_orders(&orders, state) {
                                    status = format!("Couldn't save order \u{2014} {error}");
                                }
                                next_refresh = Instant::now();
                            }
                        }
                        _ if matches!(agents, Some("agents:nextGroup" | "agents:previousGroup"))
                            && (matches!(panel, Panel::Find(_)) || editor.text.is_empty()) => {
                            let items = selectable_grouped(&groups, &collapsed);
                            if let Some(next) = jump_group(&items, selection, agents == Some("agents:nextGroup")) {
                                selection = Some(next);
                                find_restore = None;
                                implicit_heading = false;
                            }
                        }
                        // `cd` (350617689): the list holds still while a draft
                        // is composed in the status view.
                        KeyCode::Up | KeyCode::Down if normal && !editor.text.is_empty() && !repository => {}
                        KeyCode::Up | KeyCode::Down => {
                            let items = selectable_grouped(&groups, &collapsed);
                            if !items.is_empty() {
                                find_restore = None;
                                implicit_heading = false;
                                selection = match (key.code, selection.and_then(|item| items.iter().position(|candidate| *candidate == item))) {
                                    (KeyCode::Up, Some(0)) => items.last().copied(),
                                    (KeyCode::Up, Some(index)) => Some(items[index - 1]),
                                    (KeyCode::Up, None) => items.last().copied(),
                                    (KeyCode::Down, Some(index)) if index + 1 < items.len() => Some(items[index + 1]),
                                    (KeyCode::Down, Some(_)) => Some(items[0]),
                                    (KeyCode::Down, None) => Some(items[0]),
                                    _ => selection,
                                };
                            }
                        }
                        KeyCode::Enter
                            if matches!(panel, Panel::Normal)
                                && !key.modifiers.contains(KeyModifiers::CONTROL)
                                && (key.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT)
                                    || editor.text[..editor.cursor].ends_with('\\')) =>
                        {
                            if editor.text[..editor.cursor].ends_with('\\') {
                                editor.text.replace_range(editor.cursor - 1..editor.cursor, "\n");
                            } else {
                                editor.insert("\n");
                            }
                            draft_dirty = true; query_dirty = true;
                            status.clear();
                            continue;
                        }
                        KeyCode::Enter => {
                            if matches!(panel, Panel::Normal) && !bash {
                                let suggested = picked.map(|row| row.name.as_str());
                                let answer = match slash::typed(&editor.text, std::path::Path::new(cwd_here), suggested) {
                                    Some(slash::Slash::Setting) => defaults::typed(&launch, &mut window, &editor.text, None).map(Ok),
                                    Some(other) => Some(Err(other)),
                                    None => {
                                        let lowered = editor.text.trim().to_lowercase();
                                        let listing_models = suggestion_ask == Some(suggest::Ask::ModelArg);
                                        let model_query = (lowered == "/model" || lowered.starts_with("/model "))
                                            && (listing_models || picked.is_none_or(|row| row.kind == suggest::Kind::Model));
                                        if model_query {
                                            defaults::typed(&launch, &mut window, &editor.text, suggested.filter(|_| listing_models)).map(Ok)
                                        } else {
                                            None
                                        }
                                    }
                                };
                                match answer {
                                    Some(Ok(typed)) => {
                                        status.clear();
                                        match typed {
                                            defaults::Typed::Applied(text) => {
                                                editor = Editor::default();
                                                draft_dirty = true; query_dirty = true;
                                                hint = text;
                                                model = defaults::header(&defaults::resolve(&launch, &window));
                                            }
                                            defaults::Typed::Picker(picker) => {
                                                editor = Editor::default();
                                                draft_dirty = true; query_dirty = true;
                                                setting_picker = Some(picker);
                                            }
                                            defaults::Typed::Refused(text) => hint = text,
                                        }
                                        continue;
                                    }
                                    Some(Err(typed)) => {
                                        status.clear();
                                        match typed {
                                            slash::Slash::Quit => {
                                                editor = Editor::default();
                                                if let Ok(cwd) = &draft_cwd {
                                                    let _ = crate::bg::save_dispatched_fleet_draft(cwd);
                                                }
                                                quit = true;
                                                quit_by_exit = true;
                                            }
                                            slash::Slash::Logout => {
                                                editor = Editor::default();
                                                draft_dirty = true; query_dirty = true;
                                                hint = "Signing out\u{2026}".into();
                                                let (sender, receiver) = std::sync::mpsc::channel();
                                                std::thread::spawn(move || {
                                                    let outcome = tokio::runtime::Builder::new_current_thread().enable_all().build()
                                                        .map_err(|error| error.to_string())
                                                        .and_then(|runtime| runtime.block_on(crate::oauth::logout(true))
                                                            .map(|logout| logout.revoke_unconfirmed)
                                                            .map_err(|error| error.to_string()));
                                                    let _ = sender.send(outcome);
                                                });
                                                signing_out = Some(receiver);
                                            }
                                            slash::Slash::Heapdump => {
                                                editor = Editor::default();
                                                draft_dirty = true; query_dirty = true;
                                                match crate::tui::write_heapdump(&uuid::Uuid::new_v4().to_string()) {
                                                    Ok(path) => hint = format!("Heap dump written to {}", path.display()),
                                                    Err(error) => status = format!("Couldn't write heap dump \u{2014} {error}"),
                                                }
                                            }
                                            slash::Slash::Login => {
                                                editor = Editor::default();
                                                draft_dirty = true; query_dirty = true;
                                                let cwd = std::env::current_dir().unwrap_or_default();
                                                login = Some(login::Login::open(&cwd, agent_watch.session_id()));
                                            }
                                            slash::Slash::Setting => {}
                                            slash::Slash::Resume(refusal) => {
                                                if args.cwd.is_none() && !crate::config::safe_mode() {
                                                    editor = Editor::default();
                                                    draft_dirty = true; query_dirty = true;
                                                    resume_picker = Some(resume::Picker::open(std::env::current_dir().unwrap_or_default()));
                                                } else {
                                                    hint = refusal;
                                                }
                                            }
                                            slash::Slash::Unavailable(text) => hint = text,
                                        }
                                        continue;
                                    }
                                    None => {}
                                }
                                if let (Some(ask), Some(row)) = (suggestion_ask, picked) {
                                    editor.complete(ask, row);
                                    draft_dirty = true; query_dirty = true;
                                    status.clear();
                                    continue;
                                }
                            }
                            if mentions.repo_only { continue; }
                            if !editor.text.trim().is_empty() {
                                let task = mentions.prompt(&editor.text);
                                if !bash && mentions.agent.is_none() && task.trim().encode_utf16().count() < 4 {
                                    status.clear();
                                    hint = "Too short. Describe the task".into();
                                    continue;
                                }
                                // A shell-mode draft starts a session that runs it
                                // (`Ra(…, "bash")`).
                                let prompt = if bash { format!("!{}", task.trim()).into() } else { task };
                                let target = std::path::Path::new(cwd_here);
                                let (agent, mut flags) = args.fleet_respawn_flags(std::path::Path::new(launcher), mentions.agent);
                                defaults::apply_flags(&mut flags, &window);
                                let on_spare = !prompt.is_empty() && crate::bg::spare_takes(target, &agent, &flags, &prompt);
                                let launched = if on_spare {
                                    let outcome = crate::bg::claim_spare(&prompt, target, &agent, &flags);
                                    crate::bg::ensure_spare(target, &agent, &flags, false);
                                    outcome
                                } else {
                                    let (staged, ready) = std::sync::mpsc::channel();
                                    let cwd = target.to_owned();
                                    let prompt = prompt.into_owned();
                                    let task = std::thread::spawn(move || {
                                        let template = crate::bg::LaunchTemplate::Fleet { agent: &agent, staged: Some(&staged) };
                                        crate::bg::launch(&prompt, &cwd, &flags, template)
                                    });
                                    // Don't clear the draft on a local refusal. Once the record exists,
                                    // accept the next draft while the daemon starts.
                                    if let Ok(id) = ready.recv() {
                                        focus_new = Some(id.clone());
                                        dispatches.push(Dispatch {
                                            id, task, draft: std::mem::take(&mut editor), bash: std::mem::take(&mut bash),
                                            open: key.modifiers.contains(KeyModifiers::CONTROL),
                                        });
                                        status.clear();
                                        draft_dirty = true;
                                        query_dirty = true;
                                        next_refresh = Instant::now();
                                        continue;
                                    }
                                    Ok(finish_dispatch(task))
                                };
                                match launched {
                                    Ok(crate::bg::LaunchOutcome::Started(id)) => {
                                        focus_new = Some(id.clone());
                                        editor = Editor::default();
                                        bash = false;
                                        status.clear();
                                        next_refresh = Instant::now();
                                        if key.modifiers.contains(KeyModifiers::CONTROL) {
                                            if let Ok(cwd) = &draft_cwd {
                                                match crate::bg::save_dispatched_fleet_draft(cwd) {
                                                    Ok(()) => saved_draft.0.clear(),
                                                    Err(error) => status = error,
                                                }
                                            }
                                            let label = row_label(&rows, args, &id);
                                            opening_task = Some(prepare_open(id, label));
                                        } else {
                                            draft_dirty = true; query_dirty = true;
                                        }
                                    }
                                    Ok(crate::bg::LaunchOutcome::Unconfirmed(id, error)) => {
                                        status = format!("{id}: {error}");
                                        next_refresh = Instant::now();
                                    }
                                    Ok(crate::bg::LaunchOutcome::Failed(error)) => status = error,
                                    Err(error) => status = format!("{error:#}"),
                                }
                                continue;
                            }
                            let group = match selection {
                                Some(Selection::Group(group)) => Some(group),
                                None | Some(Selection::Row(_) | Selection::Fold(_)) => None,
                            };
                            if let Some(Selection::Fold(group)) = selection {
                                // `expandCap`: the fold opens for this visit, focus
                                // staying on the first row it hid.
                                fold_open = true;
                                selection = groups.members[group].get(groups.shown(group).len()).copied().map(Selection::Row);
                            } else if let Some(group) = group {
                                implicit_heading = false;
                                collapsed[group] = !collapsed[group];
                                if matches!(groups.keys.get(group), Some(GroupKey::Status(0))) {
                                    draft_dirty = true;
                                    collapse_dirty = true;
                                }
                            }
                            else if let Some(Selection::Row(index)) = selection {
                                let id = rows[index].id.clone();
                                let label = rows[index].name.clone();
                                status.clear();
                                opening_task = Some(prepare_open(id, label));
                            }
                        }
                        code if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
                            let previous = editor.text.clone();
                            editor.key(code);
                            if editor.text != previous { draft_dirty = true; query_dirty = true; }
                            status.clear();
                        }
                        _ => {}
                    }
                }
                Ok(Event::Paste(text)) if login.is_some() => {
                    if let Some(active) = &mut login {
                        active.paste(&text);
                    }
                }
                Ok(Event::Paste(_)) if setting_picker.is_some() || resume_picker.is_some() => {}
                Ok(Event::Paste(text)) => {
                    prs.note_interaction();
                    pending_delete = None;
                    match &mut panel {
                        Panel::Normal => { if !text.is_empty() { editor.insert(&text); draft_dirty = true; query_dirty = true; } }
                        Panel::Reply(_) if !reply_bash && reply_editor.text.is_empty() && text.starts_with('!') => {
                            reply_bash = true;
                            reply_editor.insert(&text[1..]);
                        }
                        Panel::Reply(_) => reply_editor.insert(&text),
                        Panel::Find(query) => {
                            if !text.is_empty() { query.insert(&text); selection = None; draft_dirty = true; query_dirty = true; }
                        }
                        Panel::Rename { editor, .. } => editor.insert(&text),
                        _ => {}
                    }
                }
                Ok(Event::FocusGained) => {
                    focused = true;
                    prs.note_focus(true);
                }
                Ok(Event::FocusLost) => {
                    focused = false;
                    prs.note_focus(false);
                }
                Ok(Event::Mouse(mouse)) if !classic && !mouse_mode::dropped(tracking, mouse.kind) => {
                    let area = terminal.get_frame().area();
                    let clicked = text_selection.activates(&mouse);
                    let copy_on_select = !clicked && matches!(mouse.kind, event::MouseEventKind::Up(MouseButton::Left))
                        && crate::config::read_global_root().get("copyOnSelect").and_then(serde_json::Value::as_bool).unwrap_or(true);
                    if let Some(text) = text_selection.mouse(&mouse, Instant::now(), copy_on_select, || drawn(&lines, area)) {
                        let _ = crate::terminal_io::clipboard::copy(&text);
                        copied_toast = Some(text_select::Toast::copied(&text, Instant::now()));
                    }
                    use event::{MouseButton, MouseEventKind};
                    let listing = matches!(panel, Panel::Normal | Panel::Find(_)) && login.is_none() && setting_picker.is_none() && resume_picker.is_none();
                    let target = list_window.item_at(mouse.row as usize);
                    let option = menu_top.and_then(|top| (mouse.row as usize).checked_sub(top))
                        .and_then(|row| menu.item_at(row, mouse.column as usize, size.width as usize))
                        .and_then(|index| suggestions.get(index));
                    match mouse.kind {
                        MouseEventKind::Moved => {
                            menu_pointer.enter(option.filter(|_| listing));
                            let enabled = listing && matches!(panel, Panel::Normal) && editor.text.is_empty();
                            if let Some(item) = pointer.enter((mouse.column, mouse.row), target.filter(|_| enabled), selection) {
                                implicit_heading = false;
                                selection = Some(item);
                                status.clear();
                                group_errors = false;
                            }
                        }
                        MouseEventKind::Up(MouseButton::Left) if clicked && listing => {
                            if let (Some(ask), Some(item)) = (suggestion_ask, option) {
                                editor.complete(ask, item);
                                menu_pointer.enter(None);
                                draft_dirty = true;
                                query_dirty = true;
                                status.clear();
                                continue;
                            }
                            if let Some(item) = target {
                                pointer.highlight = None;
                                if editor.text.is_empty() {
                                    selection = Some(item);
                                    find_restore = None;
                                    implicit_heading = false;
                                } else if let Selection::Row(index) = item {
                                    draft_target = Some(rows[index].id.clone());
                                }
                            }
                            match target {
                                Some(Selection::Row(index)) => {
                                    let id = rows[index].id.clone();
                                    if dispatches.iter().any(|d| d.id == id) { continue; }
                                    let label = rows[index].name.clone();
                                    status.clear();
                                    opening_task = Some(prepare_open(id, label));
                                }
                                Some(Selection::Group(group)) if matches!(panel, Panel::Normal) => {
                                    if let Some(folded) = collapsed.get_mut(group) {
                                        *folded = !*folded;
                                    }
                                    if matches!(groups.keys.get(group), Some(GroupKey::Status(0))) {
                                        draft_dirty = true;
                                        collapse_dirty = true;
                                    }
                                }
                                Some(Selection::Fold(group)) => {
                                    fold_open = true;
                                    selection = groups.members[group].get(groups.shown(group).len()).copied().map(Selection::Row);
                                }
                                Some(Selection::Group(_)) | None => {}
                            }
                        }
                        MouseEventKind::ScrollUp if listing => list_window.scroll = list_window.scroll.saturating_sub(3),
                        MouseEventKind::ScrollDown if listing => list_window.scroll = (list_window.scroll + 3).min(list_window.max_scroll),
                        _ => {}
                    }
                }
                Ok(_) => {}
                Err(_) => quit = true,
            },
            Ok(false) => {}
            Err(_) => quit = true,
        }
        if !quit && opening_task.as_ref().is_some_and(|open| open.task.is_finished()) && !event::pending_escape_key() {
            let Some(result) = terminal_guard.attach(&mut terminal, classic, opening_task.take().unwrap()) else { return 1; };
            if let Err(error) = result { status = error; }
            next_refresh = Instant::now();
        }
        if let Some(receiver) = &signing_out {
            match receiver.try_recv() {
                Ok(Ok(revoke_unconfirmed)) => {
                    signing_out = None;
                    after_exit = revoke_unconfirmed.then(crate::oauth::revoke_unconfirmed_message);
                    quit = true;
                }
                Ok(Err(error)) => {
                    signing_out = None;
                    hint.clear();
                    status = format!("Couldn't sign out \u{2014} {error}");
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => hint = "Signing out\u{2026}".into(),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => signing_out = None,
            }
        }
        // Pull request answers move rows between sections as they land; the
        // sections' fold state and a selected heading follow their keys.
        if prs.take_answers(&mut rows) {
            let mut next_groups = Groups::new(&rows, repository, &pins);
            if let Panel::Find(query) = &panel { next_groups.filter(&rows, &query.text); }
            collapsed = remap_collapsed(&groups, &next_groups, &collapsed);
            if let Some(Selection::Group(group)) = selection {
                selection = groups.keys.get(group)
                    .and_then(|key| next_groups.keys.iter().position(|item| item == key))
                    .map(Selection::Group)
                    .or(selection);
            }
        }
        let now = Instant::now();
        stopping.retain_mut(|stop| {
            let stop_due = stop.stop_deadline.is_some_and(|deadline| now >= deadline);
            let remove_due = stop.remove_deadline.is_some_and(|deadline| now >= deadline);
            if !stop_due && !remove_due { return true; }
            if crate::bg::job_identity(&stop.id).as_ref() != Some(&stop.identity) {
                next_refresh = now;
                return false;
            }
            group_errors = false;
            if !crate::platform::process_exists(stop.pid as i32) {
                let result = crate::bg::stop_job_checked(&stop.id, Some(&stop.identity), None, None, None)
                    .and_then(|_| if stop.remove_deadline.is_some() {
                        crate::bg::remove_job_checked(&stop.id, Some(&stop.identity), None, None).map_err(|e| match e {
                            crate::bg::RemoveError::Changed(reason) | crate::bg::RemoveError::Other(reason) => reason,
                        })
                    } else { Ok(()) });
                if let Err(reason) = result { status = reason; }
                next_refresh = now;
                return false;
            }
            if remove_due {
                failed_removals.insert(stop.id.clone(), (stop.identity.clone(), stop.grouped));
                status = "Couldn't remove — session may still be running".into();
                next_refresh = now;
                return false;
            }
            stop.stop_deadline = None;
            status = "Couldn't stop — session may still be running".into();
            if stop.remove_deadline.is_none() && rows.iter().any(|row| row.id == stop.id) {
                pending_delete = Some(DeleteTarget::Row { id: stop.id.clone(), just_killed: false, held: None });
                next_refresh = now + Duration::from_secs(2);
            }
            stop.remove_deadline.is_some()
        });
        if Instant::now() >= next_refresh {
            pending_delete = None;
            let previous_index = selection.and_then(|item| {
                selectable_grouped(&groups, &collapsed).iter().position(|candidate| *candidate == item)
            });
            let previous_id = match selection {
                Some(Selection::Row(index)) => rows.get(index).map(|row| (row.id.clone(), identities.get(&row.id).cloned().flatten())),
                _ => None,
            };
            let previous_group = match selection {
                Some(Selection::Group(group)) => groups.keys.get(group).cloned(),
                _ => None,
            };
            (rows, identities) = snapshot_rows(args, &mut prs);
            rows.retain(|row| !stopping.iter().any(|stop| stop.remove_deadline.is_some() && stop.id == row.id
                && identities.get(&row.id).and_then(Option::as_ref) == Some(&stop.identity)));
            target_catalog = None;
            notify_agents(&mut agent_watch, args, selected_id);
            match crate::bg::load_pins() {
                Ok(updated) => pins = updated,
                Err(error) => status = error,
            }
            let mut next_groups = Groups::new(&rows, repository, &pins);
            let mut restored_group = None;
            failed_removals.retain(|id, (identity, grouped)| {
                let Some(index) = rows.iter().position(|row| &row.id == id) else { return false };
                if identities.get(id).and_then(Option::as_ref) != Some(identity) { return false; }
                rows[index].detail = REMOVE_FAILED.into();
                if *grouped {
                    restored_group = next_groups.row_group(index);
                    *grouped = false;
                }
                true
            });
            let search = match &panel {
                Panel::Find(query) => Some(next_groups.filter(&rows, &query.text)),
                _ => None,
            };
            collapsed = remap_collapsed(&groups, &next_groups, &collapsed);
            if matches!(&panel, Panel::Reply(id) if !rows.iter().any(|row| &row.id == id)) {
                panel = Panel::Normal;
                reply_editor = Editor::default();
                status = "Session no longer exists".into();
            }
            peek_data = None;
            if let Some((id, identity)) = previous_id {
                let current = rows.iter().position(|row| row.id == id);
                let same = identity.as_ref().is_some_and(|before| identities.get(&id).and_then(|value| value.as_ref()) == Some(before));
                selection = current.filter(|_| same).map(Selection::Row);
                if !same {
                    if matches!(&panel, Panel::Reply(reply_id) if reply_id == &id) {
                        panel = Panel::Normal;
                        reply_editor = Editor::default();
                        status = "Session no longer exists".into();
                    }
                    if let Some(index) = current {
                        selection = next_groups.row_group(index).map(Selection::Group);
                    }
                }
            }
            if previous_group.is_some() {
                selection = previous_group.as_ref().and_then(|key| next_groups.keys.iter().position(|item| item == key))
                    .filter(|group| !next_groups.members[*group].is_empty()).map(Selection::Group);
            }
            if let Some(Selection::Row(index)) = selection {
                if let Some(group) = next_groups.row_group(index) {
                    if !next_groups.unfold && collapsed[group] {
                        selection = Some(Selection::Group(group));
                    }
                }
            }
            if selection.is_none() {
                selection = restored_group.map(Selection::Group);
            }
            if selection.is_none() {
                selection = if let Some(terms) = &search {
                    next_groups.find_home(&rows, terms)
                } else {
                    let items = selectable_grouped(&next_groups, &collapsed);
                    previous_index.and_then(|index| items.get(index).or_else(|| items.last()).copied())
                        .or_else(|| initial_grouped_selection(&rows, &next_groups))
                };
            }
            if let Some(Selection::Row(index)) = selection {
                if let Some(group) = next_groups.row_group(index) {
                    if !next_groups.unfold && collapsed[group] { selection = Some(Selection::Group(group)); }
                }
            }
            for dispatch in &dispatches {
                if let Some(row) = rows.iter_mut().find(|row| row.id == dispatch.id) {
                    row.busy = true;
                }
            }
            if let Some(id) = focus_new.take() {
                if let Some(index) = rows.iter().position(|row| row.id == id) {
                    if let Some(group) = next_groups.row_group(index) {
                        collapsed[group] = false;
                        selection = Some(Selection::Row(index));
                        implicit_heading = false;
                    }
                }
            }
            crate::bg::note_spare_live();
            refresh_origin_fate();
            next_refresh = Instant::now() + Duration::from_secs(2);
        }
    }
    let restored = terminal_guard.restore();
    for dispatch in dispatches {
        if matches!(finish_dispatch(dispatch.task), crate::bg::LaunchOutcome::Failed(_))
            && editor.text.is_empty() && !bash && matches!(panel, Panel::Normal)
        {
            if let Ok(cwd) = &draft_cwd {
                if let Err(error) = crate::bg::save_fleet_draft(cwd, Some(&dispatch.draft.text), None) {
                    eprintln!("{error}");
                }
            }
            editor = dispatch.draft;
        }
    }
    if quit_by_exit {
        retire_origin_on_quit();
    }
    if let Some(text) = after_exit {
        eprintln!("{text}");
    }
    if restored { 0 } else { 1 }
}

fn add(lines: &mut Vec<Line<'static>>, text: String, style: Style) {
    lines.push(Line::from(Span::styled(text, style)));
}

fn add_dim(lines: &mut Vec<Line<'static>>, text: String, style: Style) {
    let leading = text.len() - text.trim_start_matches(' ').len();
    lines.push(Line::from(vec![
        Span::raw(text[..leading].to_string()),
        Span::styled(text[leading..].to_string(), style),
    ]));
}

fn add_header_line(lines: &mut Vec<Line<'static>>, text: String, theme: Option<&Theme>, dim: Style) {
    let Some(theme) = theme else {
        add(lines, text, Style::default());
        return;
    };
    let middle = format!("{}  ", Theme::mikmik_logo_plain(1));
    let feet = format!("{}  ", Theme::mikmik_logo_plain(2));
    if let Some(rest) = text.strip_prefix(&middle) {
        let mut spans = theme.mikmik_logo_row(1);
        spans.push(Span::raw("  "));
        spans.push(Span::styled(rest.to_string(), dim));
        lines.push(Line::from(spans));
    } else if let Some(rest) = text.strip_prefix(&feet) {
        let mut spans = theme.mikmik_logo_row(2);
        spans.push(Span::raw("  "));
        spans.push(Span::styled(rest.to_string(), dim));
        lines.push(Line::from(spans));
    } else {
        add_dim(lines, text, dim);
    }
}

#[derive(Default)]
struct ListPointer {
    cell: Option<(u16, u16)>,
    over: Option<Selection>,
    highlight: Option<Selection>,
}

impl ListPointer {
    // Focus changes on entry, not on horizontal motion after an arrow key.
    // Leaving the list preserves the last pointer-driven highlight.
    fn enter(&mut self, cell: (u16, u16), target: Option<Selection>, selection: Option<Selection>) -> Option<Selection> {
        if self.cell.replace(cell) == Some(cell) || std::mem::replace(&mut self.over, target) == target {
            return None;
        }
        let item = target.filter(|item| Some(*item) != selection)?;
        self.highlight = Some(item);
        Some(item)
    }
}

#[derive(Default)]
struct ListWindow {
    targets: Vec<Option<Selection>>,
    scroll: usize,
    max_scroll: usize,
    focus: Option<Selection>,
    height: usize,
}

impl ListWindow {
    fn mark(&mut self, row: usize, item: Selection) {
        self.targets.resize(row, None);
        self.targets.push(Some(item));
    }

    fn trim_top(&mut self, count: usize) {
        self.targets.drain(..count.min(self.targets.len()));
    }

    fn item_at(&self, row: usize) -> Option<Selection> {
        self.targets.get(row).copied().flatten()
    }

    fn clip(&mut self, lines: &mut Vec<Line<'static>>, height: usize, selection: Option<Selection>, blocks: &[std::ops::Range<usize>]) {
        let inset = usize::from(height >= 2);
        let end = height - inset;
        self.max_scroll = lines.len().saturating_sub(end);
        if (self.focus != selection || self.height != height) && end > inset {
            if let Some(row) = selection.and_then(|item| self.targets.iter().position(|target| *target == Some(item))) {
                self.scroll = if self.targets[..row].iter().all(Option::is_none) {
                    0
                } else {
                    self.scroll.clamp((row + 1).saturating_sub(end), row.saturating_sub(inset))
                };
            }
        }
        self.focus = selection;
        self.height = height;
        self.scroll = self.scroll.min(self.max_scroll);
        lines.drain(..self.scroll);
        self.trim_top(self.scroll);
        lines.truncate(end);
        self.targets.truncate(end);
        // A multiline block still visible below the top inset paints into it.
        let spans_top = blocks.iter().any(|block| block.contains(&self.scroll) && self.scroll + 1 < block.end);
        if height > 0 && self.scroll != 0 && !spans_top {
            lines[0] = Line::default();
            if let Some(first) = self.targets.first_mut() { *first = None; }
        }
        lines.resize_with(height, Line::default);
    }
}

#[derive(Default)]
struct Chrome<'a> {
    chip: Vec<Span<'static>>,
    draft: &'a str,
    bash: bool,
    motion: Motion,
    hover: Option<Selection>,
    implicit_heading: bool,
    repo_only: bool,
    starting: bool,
    opening: Option<&'a str>,
    extra_rows: usize,
    query: Option<&'a str>,
}

#[cfg(test)]
fn line_text(line: &Line<'_>) -> String {
    line.spans.iter().map(|span| span.content.as_ref()).collect()
}

fn paint_hover(line: &mut Line<'static>, width: usize, theme: Option<&Theme>) {
    let Some(theme) = theme else { return };
    let used: usize = line.spans.iter().map(|span| span.content.as_ref().width()).sum();
    if used < width {
        line.spans.push(Span::raw(" ".repeat(width - used)));
    }
    for span in &mut line.spans {
        span.style = span.style.bg(theme.user_bg);
    }
}

#[allow(clippy::too_many_arguments)]
fn frame_full(
    rows: &[ViewRow],
    counts: [usize; 3],
    selection: Option<Selection>,
    collapsed: &[bool],
    pending_delete: Option<&DeleteTarget>,
    model: &str,
    effective_cwd: &str,
    width: usize,
    height: usize,
    classic: bool,
    theme: Option<&Theme>,
    groups: &Groups,
    repository: bool,
    rename: Option<(&str, &Editor)>,
    chrome: &Chrome<'_>,
    window: &mut ListWindow,
) -> Vec<Line<'static>> {
    // A find shows every section open (`collapsed: Wt`, empty while filtering).
    let collapsed: &[bool] = if groups.unfold { &[] } else { collapsed };
    let composer_focused = chrome.bash || !chrome.draft.is_empty();
    let dim = theme.map_or_else(|| Style::default().add_modifier(Modifier::DIM), Theme::dim_style);
    let title = Style::default().add_modifier(Modifier::BOLD);
    let suggestion = theme.map_or_else(Style::default, |theme| Style::default().fg(theme.suggestion));
    let mut lines: Vec<Line<'static>> = Vec::new();
    window.targets.clear();

    add(&mut lines, String::new(), Style::default());
    let logo = width >= 70;
    let model_line = format!(
        "{}New sessions: {model}",
        if logo { format!("{}  ", Theme::mikmik_logo_plain(1)) } else { String::new() }
    );
    // `vJt().cwd` is the launcher's folder with home as `~` (`Kr`); a target
    // folder other than it is named with `bs` (`Wl`, 350553847).
    let home = layout::home();
    let process_cwd = std::env::current_dir().map(|cwd| cwd.display().to_string()).unwrap_or_default();
    let launcher = layout::tildify(&process_cwd, home.as_deref(), false);
    let shown_path = if effective_cwd == process_cwd { launcher.clone() } else { layout::tildify(effective_cwd, home.as_deref(), true) };
    let inline_prefix = format!("{model_line} \u{b7} ");
    let inline = inline_prefix.width() + launcher.width() <= width;
    let counts_line = if counts == [0, 0, 0] {
        "nothing running".to_string()
    } else {
        counts.into_iter().zip(["awaiting input", "working", "completed"])
            .filter(|(count, _)| *count > 0)
            .map(|(count, label)| format!("{count} {label}"))
            .collect::<Vec<_>>().join(" \u{b7} ")
    };
    if !classic && height < 15 + usize::from(!inline) + groups.rows_before_completed(collapsed) {
        add_dim(&mut lines, counts_line, dim);
    } else {
        if let Some(theme) = theme {
            let mut spans = Vec::new();
            if logo {
                spans.extend(theme.mikmik_logo_row(0));
                spans.push(Span::raw("  "));
            }
            spans.push(Span::styled("MikMik", title));
            spans.push(Span::raw(" "));
            spans.push(Span::styled(format!("v{}", crate::config::VERSION), dim));
            lines.push(Line::from(spans));
        } else if logo {
            add(&mut lines, format!("{}  MikMik v{}", Theme::mikmik_logo_plain(0), crate::config::VERSION), Style::default());
        } else {
            add(&mut lines, format!("MikMik v{}", crate::config::VERSION), Style::default());
        }
        let path_prefix = if logo { format!("{}  ", Theme::mikmik_logo_plain(2)) } else { String::new() };
        let path_line = if inline {
            format!("{inline_prefix}{}", layout::compact_path(&shown_path, width.saturating_sub(inline_prefix.width()).max(1)))
        } else {
            add_header_line(&mut lines, model_line, theme, dim);
            format!("{path_prefix}{}", layout::compact_path(&shown_path, width.saturating_sub(path_prefix.width()).max(1)))
        };
        add_header_line(&mut lines, path_line, theme, dim);
        let counts_prefix = if !logo { "" } else if inline { path_prefix.as_str() } else { "           " };
        add_header_line(&mut lines, format!("{counts_prefix}{counts_line}"), theme, dim);
    }
    add(&mut lines, String::new(), Style::default());
    if HANDOFF.load(std::sync::atomic::Ordering::Relaxed) {
        let notice = match origin_fate_now() {
            Fate::Ends => format!("{HANDOFF_NOTICE} and ends it"),
            Fate::Stays => format!("{HANDOFF_NOTICE} and it keeps running"),
            Fate::Unknown | Fate::Lapses => HANDOFF_NOTICE.to_string(),
        };
        for line in wrap(&notice, width.saturating_sub(4).max(1)) {
            add_dim(&mut lines, format!("  {line}"), dim);
        }
        add(&mut lines, String::new(), Style::default());
    }

    let mut blocks = [1..lines.len() - 1, 0..0, 0..0, 0..0];
    let sole_current = !composer_focused && rows.iter().all(|row| crate::agentview::row_is_current(&row.id));
    let blurb = if sole_current { wrap(BLURB, width) } else { Vec::new() };
    let titles = [NEEDS, WORKING, COMPLETED];
    if rows.is_empty() && sole_current {
        let hints: [&[&str]; 3] = [&[NEEDS_HINT], &[WORKING_HINT], &[COMPLETED_HINT]];
        for (index, title_text) in titles.iter().enumerate() {
            let start = lines.len();
            add(&mut lines, (*title_text).to_string(), title);
            for hint in hints[index] {
                for line in wrap(hint, width) {
                    add_dim(&mut lines, line, dim);
                }
            }
            blocks[index + 1] = start..lines.len();
            if classic || index + 1 < titles.len() {
                add(&mut lines, String::new(), Style::default());
            }
        }
    } else if !rows.is_empty() {
        // Rows sit on consecutive lines; one blank line separates a group from
        // the next header.
        let mut drawn = false;
        let (widest, age_width) = groups.members.iter().flatten().fold((0, 0), |(name, age), &index| {
            let row = &rows[index];
            (name.max(row.name.width()), age.max(age_text(row.age_ms).width()))
        });
        let detail_col = layout::label_width(width, widest) + 4;
        let headings = groups.members.iter().filter(|members| !members.is_empty()).count();
        let dispatch_target = if !composer_focused {
            None
        } else if !repository {
            groups.keys.iter().position(|key| *key == GroupKey::Status(1))
        } else {
            match selection {
                Some(Selection::Row(row)) => groups.keys.iter().position(|key| *key == GroupKey::Repository(rows[row].cwd.clone())),
                Some(Selection::Group(group)) => (!matches!(groups.keys.get(group), Some(GroupKey::Pinned))).then_some(group),
                Some(Selection::Fold(group)) => Some(group),
                None => None,
            }
        };
        for (index, key) in groups.keys.iter().enumerate() {
            // Every heading sits in the two-column pointer gutter (`Zh`);
            // a folder is named with `~` and cut by `E1t`.
            let title_text = match key {
                GroupKey::Pinned => "  Pinned".to_string(),
                GroupKey::Status(group) => titles.get(*group).copied().unwrap_or(REVIEW).to_string(),
                GroupKey::Repository(path) => format!("  {}",
                    layout::compact_path(&layout::tildify(path, home.as_deref(), true), width.saturating_sub(10).max(10))),
            };
            let group = &groups.members[index];
            if group.is_empty() {
                if sole_current {
                    if let GroupKey::Status(section) = key {
                        if let Some(hint) = [NEEDS_HINT, WORKING_HINT, COMPLETED_HINT].get(*section) {
                            if drawn {
                                add(&mut lines, String::new(), Style::default());
                            }
                            add(&mut lines, title_text.clone(), title);
                            for line in wrap(hint, width) {
                                add_dim(&mut lines, line, dim);
                            }
                            drawn = true;
                        }
                    }
                }
                continue;
            }
            if drawn {
                add(&mut lines, String::new(), Style::default());
            }
            let folded = collapsed.get(index).copied().unwrap_or(false);
            let focused_heading = selection == Some(Selection::Group(index)) && !composer_focused;
            let text = &title_text[2..];
            let heading_style = if focused_heading {
                selected_style(title, theme)
            } else if theme.is_some() {
                if dispatch_target == Some(index) {
                    Style::default().add_modifier(Modifier::BOLD)
                } else if matches!(key, GroupKey::Status(_)) && !composer_focused {
                    title
                } else if (!repository || matches!(key, GroupKey::Pinned)) && !composer_focused && headings > 1
                    && matches!(selection, Some(Selection::Row(row)) if group.contains(&row)) {
                    dim.add_modifier(Modifier::BOLD)
                } else { dim }
            } else { title };
            let mut line = if let Some(theme) = theme {
                let mut spans = Vec::new();
                let gap = if folded { " " } else { "" };
                if focused_heading {
                    spans.push(Span::styled("❯ ", Style::default().fg(theme.suggestion)));
                } else {
                    spans.push(Span::raw("  "));
                }
                spans.push(Span::styled(format!("{text}{gap}"), heading_style));
                // A folded section's count is always dim (350570400).
                if folded {
                    spans.push(Span::styled(group.len().to_string(), heading_style.fg(theme.dim)));
                }
                if focused_heading {
                    let used: usize = spans.iter().map(|span| span.content.as_ref().width()).sum();
                    spans.push(Span::styled(" ".repeat(width.saturating_sub(used)), Style::default()));
                }
                Line::from(spans)
            } else {
                let count = if folded { format!(" {}", group.len()) } else { String::new() };
                Line::from(Span::styled(format!("{}{text}{count}", if focused_heading { "❯ " } else { "  " }), heading_style))
            };
            if focused_heading && chrome.hover == selection {
                paint_hover(&mut line, width, theme);
            }
            window.mark(lines.len(), Selection::Group(index));
            lines.push(line);
            if sole_current {
                if let GroupKey::Status(section) = key {
                    if let Some(hint) = [NEEDS_HINT, WORKING_HINT, COMPLETED_HINT].get(*section) {
                        for line in wrap(hint, width) {
                            add_dim(&mut lines, line, dim);
                        }
                    }
                }
            }
            if folded {
                drawn = true;
                continue;
            }
            let shown = groups.shown(index);
            for &row_index in shown {
                let row = &rows[row_index];
                let selected_row = selection == Some(Selection::Row(row_index));
                let focused_row = selected_row && !composer_focused;
                let origin = crate::agentview::row_is_current(&row.id);
                let base = row_detail(row, focused_row, origin);
                let status_detail = repository.then(|| format!("{} · {}", status_word(row).unwrap_or(&row.state), base));
                let armed = pending_delete.filter(|target| target.selected(selection, rows) && target.contains(row));
                let opening = chrome.opening == Some(row.id.as_str());
                let detail = match armed {
                    Some(target) => target.armed_detail(),
                    None if opening => "opening… · esc to cancel",
                    None => status_detail.as_deref().unwrap_or(&base),
                };
                let glyph = if opening {
                    if chrome.motion.reduced { "●" } else { layout::spinner_frame(chrome.motion.ghostty, chrome.motion.elapsed_ms) }
                } else {
                    glyph(row, chrome.motion)
                };
                let mut line = if let Some((_, name_editor)) = rename.filter(|(id, _)| *id == row.id) {
                    let edited = ViewRow {
                        id: row.id.clone(), state: row.state.clone(), cwd: row.cwd.clone(),
                        name: name_editor.text.clone(), detail: row.detail.clone(), prs: row.prs,
                        pr_id: row.pr_id.clone(), age_ms: row.age_ms, updated_age_ms: row.updated_age_ms,
                        order: row.order, state_order: row.state_order, needs: row.needs.clone(),
                        listing: row.listing, busy: row.busy, pr: row.pr.clone(), record: row.record.clone(),
                        tail: row.tail.clone(),
                    };
                    let mut line = styled_row_line(&edited, detail, width, detail_col, age_width, theme, true, repository, armed.is_some(), origin, glyph);
                    line.spans[0].content = format!("❯ {}", line.spans[0].content).into();
                    if let Some(theme) = theme { line.spans[0].style = Style::default().fg(theme.suggestion); }
                    if theme.is_none() {
                        for span in &mut line.spans { span.style = Style::default(); }
                    }
                    let base = line.spans[2].style;
                    let mut name = editor_line_with_prefix(name_editor, 41.min(width.saturating_sub(2)), " ");
                    for span in &mut name.spans { span.style = base.patch(span.style); }
                    let name_width: usize = name.spans.iter().map(|span| span.content.as_ref().width()).sum();
                    let original_width = line.spans[2].content.as_ref().width();
                    let growth = name_width.saturating_sub(original_width);
                    let gap = growth.min(line.spans[3].content.len());
                    let padding = " ".repeat(original_width.saturating_sub(name_width));
                    line.spans[3].content = format!("{padding}{}", &line.spans[3].content[gap..]).into();
                    line.spans.splice(2..3, name.spans);
                    line
                } else if let Some(theme) = theme {
                    let mut line = styled_row_line(row, detail, width, detail_col, age_width, Some(theme),
                        focused_row, repository, armed.is_some(), origin, glyph);
                    if selected_row && composer_focused { line.spans[2].style = Style::default(); }
                    if focused_row {
                        line.spans[0] = Span::styled("❯", Style::default().fg(theme.suggestion));
                        line.spans.insert(1, Span::raw(" "));
                    } else {
                        line.spans[0] = Span::raw("  ");
                    }
                    line
                } else {
                    Line::from(Span::raw(format!("{}{}", if focused_row { "❯ " } else { "  " }, row_line(row, detail, width, detail_col, age_width, glyph))))
                };
                if focused_row && chrome.hover == selection {
                    paint_hover(&mut line, width, theme);
                }
                window.mark(lines.len(), Selection::Row(row_index));
                lines.push(line);
            }
            // The fold row (350571165): `… N more`, selectable like a row.
            if shown.len() < group.len() {
                let focused_fold = selection == Some(Selection::Fold(index)) && !composer_focused;
                let mut line = Line::from(vec![
                    Span::styled(if focused_fold { "❯ " } else { "  " }, if focused_fold { suggestion } else { Style::default() }),
                    Span::styled(format!("\u{2026} {} more", group.len() - shown.len()), if focused_fold { suggestion } else { dim }),
                ]);
                if focused_fold && chrome.hover == selection {
                    paint_hover(&mut line, width, theme);
                }
                window.mark(lines.len(), Selection::Fold(index));
                lines.push(line);
            }
            drawn = true;
        }
        if groups.members.iter().all(Vec::is_empty) {
            add_dim(&mut lines, format!("  No sessions match \"{}\"", chrome.query.unwrap_or_default()), dim);
        }
    }
    let bash_colour = chrome.bash.then(|| theme.map_or(Color::Magenta, |theme| theme.mode));
    let label = hint_actions(chrome, selection, rows, collapsed, pending_delete, width, bash_colour);
    let notice = if UPDATE_INSTALLED.load(std::sync::atomic::Ordering::Relaxed) {
        let colour = theme.map_or(Color::Reset, |theme| theme.success);
        Some((crate::updater::installed_notice(), Style::default().fg(colour)))
    } else if UPDATE_FAILED.load(std::sync::atomic::Ordering::Relaxed) {
        let colour = theme.map_or(Color::Reset, |theme| theme.error);
        Some((crate::updater::failed_notice(), Style::default().fg(colour)))
    } else {
        None
    };
    let footer_height = 4 + usize::from(notice.is_some()) + chrome.extra_rows;
    let blurb_height = if blurb.is_empty() { 0 } else { blurb.len() + 1 };
    if !classic {
        let list_height = height.saturating_sub(footer_height + blurb_height);
        window.clip(&mut lines, list_height, selection.filter(|_| !composer_focused), &blocks);
    }
    let visible_blurb = if classic { blurb.len() } else { blurb.len().min(height.saturating_sub(footer_height + 1)) };
    for line in blurb.into_iter().take(visible_blurb) {
        add_dim(&mut lines, line, dim);
    }
    if sole_current {
        add(&mut lines, String::new(), Style::default());
    }
    // The composer's rules turn `bashBorder` in shell mode (`Ku`, 350604612).
    let rule = "\u{2500}".repeat(width);
    let rule_style = match bash_colour {
        Some(colour) if theme.is_some() => Style::default().fg(colour),
        _ => Style::default().add_modifier(Modifier::DIM),
    };
    lines.push(Line::from(Span::styled(rule.clone(), rule_style)));
    if let Some(colour) = bash_colour {
        lines.push(Line::from(Span::styled("!", Style::default().fg(colour))));
    } else if theme.is_some() && rename.is_none() {
        lines.push(Line::from(vec![
            Span::styled("\u{276f}", dim),
            Span::raw(" "),
            Span::styled("d", Style::default().add_modifier(Modifier::REVERSED)),
            Span::styled(&PLACEHOLDER[1..], dim),
        ]));
    } else {
        lines.push(Line::from(Span::styled(format!("\u{276f} {PLACEHOLDER}"), dim)));
    }
    lines.push(Line::from(Span::styled(rule, rule_style)));
    lines.push(footer_line(label, width, theme));
    if let Some((text, style)) = notice {
        lines.push(Line::from(Span::styled(text, style)));
    }
    lines
}

/// The roster as tests draw it, with the footer chip as a plain model name.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn frame_grouped(
    rows: &[ViewRow], counts: [usize; 3], selection: Option<Selection>, collapsed: &[bool],
    _removed_row: bool, pending_delete: Option<&DeleteTarget>, model: &str, alias: &str,
    effective_cwd: &str, width: usize, height: usize, classic: bool, theme: Option<&Theme>,
    groups: &Groups, repository: bool, rename: Option<(&str, &Editor)>, composer_focused: bool,
) -> Vec<Line<'static>> {
    let chrome = Chrome {
        chip: if alias.is_empty() { Vec::new() } else { vec![Span::raw(alias.to_string())] },
        draft: if composer_focused { "draft" } else { "" },
        ..Chrome::default()
    };
    frame_full(rows, counts, selection, collapsed, pending_delete, model, effective_cwd, width, height, classic,
        theme, groups, repository, rename, &chrome, &mut ListWindow::default())
}

#[cfg(test)]
fn frame(
    rows: &[ViewRow], counts: [usize; 3], selection: Option<Selection>, collapsed: &[bool],
    removed_row: bool, pending_delete: Option<&DeleteTarget>, model: &str, alias: &str,
    effective_cwd: &str, width: usize, height: usize, classic: bool, theme: Option<&Theme>,
) -> Vec<Line<'static>> {
    frame_grouped(rows, counts, selection, collapsed, removed_row, pending_delete, model, alias,
        effective_cwd, width, height, classic, theme, &Groups::new(rows, false, &[]), false, None, false)
}

#[cfg(test)]
mod interaction_tests {
    use super::*;

    fn hints(chip: &str, selection: Option<Selection>, rows: &[ViewRow], collapsed: &[bool], pending: Option<&DeleteTarget>, width: usize) -> String {
        let chip: Vec<Span<'static>> = if chip.is_empty() { Vec::new() } else { vec![Span::raw(chip.to_string())] };
        hint_actions(&Chrome { chip, ..Chrome::default() }, selection, rows, collapsed, pending, width, None).iter()
            .map(|span| span.content.as_ref()).collect::<Vec<_>>().join(" · ")
    }

    #[test]
    fn a_left_arrow_view_starts_sessions_in_the_sessions_folder() {
        let folder = std::path::PathBuf::from("/work/after-cd");
        assert!(launcher_follows_session());
        assert_eq!(launcher_folder(true, Some(folder.clone())), Some(folder.clone()));
        assert_eq!(launcher_folder(false, Some(folder)), None);
        assert_eq!(launcher_folder(true, None), None);
    }

    #[test]
    fn rows_reserve_a_shared_age_column_for_detail() {
        let row = |id: &str, days: i64| ViewRow {
            id: id.into(), state: "blocked".into(), cwd: String::new(), name: id.into(),
            detail: "abcdefghijklmnop".into(), prs: 0, pr_id: None,
            age_ms: days * 86_400_000, updated_age_ms: 0, order: 0.0, state_order: 0.0, needs: None,
            listing: 0, busy: false, pr: Default::default(), record: Default::default(), tail: None,
        };
        let rows = vec![row("a", 6), row("b", 15)];
        let lines = frame(&rows, [2, 0, 0], None, &[false; 3], false, None,
            "model", "", "", 30, 24, true, None);
        let text: Vec<String> = lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect();
        assert!(text.iter().any(|line| line.contains("abcdef…   6d")));
        assert!(text.iter().any(|line| line.contains("abcdef…  15d")));
    }
    #[test]
    fn roster_styles_follow_status_and_composer_focus() {
        let theme = Theme::for_name("dark");
        let make = |state: &str, needs: Option<&str>, busy: bool, waiting: bool| ViewRow {
            id: "a".into(), state: state.into(), cwd: "/repo".into(), name: "job".into(),
            detail: "waiting".into(), prs: 0, pr_id: None, age_ms: 0, updated_age_ms: 0, order: 0.0, state_order: 0.0, needs: needs.map(str::to_string),
            listing: 0, busy, pr: crate::fleet_pr::RowPr { waiting, ..Default::default() }, record: Default::default(), tail: None,
        };
        let row = make("blocked", Some("Choose an option"), false, false);
        let line = styled_row_line(&row, "Needs you · waiting", 60, 16, 2, Some(&theme), false, true, false, false, glyph(&row, Motion::default()));
        assert_eq!(line.spans[1].style.fg, Some(theme.warning));
        assert_eq!(line.spans[2].style.fg, Some(theme.dim));
        assert_eq!(line.spans[4].content, "Needs you");
        assert_eq!(line.spans[4].style.fg, Some(theme.warning));
        assert_eq!(line.spans[5].style.fg, Some(theme.dim));
        let idle = make("blocked", Some(crate::bg::NEEDS_PROMPT), false, false);
        assert_eq!(status_word(&idle), Some("Idle"));
        let line = styled_row_line(&idle, "Idle · waiting", 60, 16, 2, Some(&theme), false, true, false, false, "✻");
        assert_eq!(line.spans[1].style.fg, Some(theme.warning));
        assert_eq!(line.spans[4].content, "Idle");
        assert_eq!(line.spans[4].style, theme.dim_style());
        assert_eq!(status_word(&make("blocked", None, false, true)), Some("Needs you"));
        let working = make("working", None, true, false);
        let line = styled_row_line(&working, "Working · waiting", 60, 16, 2, Some(&theme), false, true, false, false, "✳");
        assert_eq!(line.spans[4].content, "Working");
        assert_eq!(line.spans[4].style, theme.dim_style());
        let selected = styled_row_line(&row, "waiting", 60, 16, 2, Some(&theme), true, false, false, false, "✻");
        assert_eq!(selected.spans[2].style.fg, Some(theme.suggestion));
        let completed = ViewRow {
            id: "b".into(), state: "done".into(), cwd: "/repo".into(), name: "job".into(),
            detail: "waiting".into(), prs: 0, pr_id: None, age_ms: 0, updated_age_ms: 0, order: 0.0, state_order: 0.0, needs: None,
            listing: 0, busy: false, pr: Default::default(), record: Default::default(), tail: None,
        };
        let light = Theme::for_name("light");
        let line = styled_row_line(&completed, "Done · waiting", 60, 16, 2, Some(&light), true, true, false, false, "∙");
        assert_eq!(line.spans[1].style.fg, Some(light.success));
        assert_eq!(line.spans[2].style.fg, Some(light.suggestion));
        let tiny = styled_row_line(&row, "Needs you · waiting", 0, 16, 2, Some(&theme), false, true, false, false, glyph(&row, Motion::default()));
        assert!(tiny.spans.iter().map(|span| span.content.as_ref()).collect::<String>().starts_with("✻ "));
        if crate::runtime_env::var_os("NO_COLOR").is_none() {
            let rows = [row];
            let groups = Groups::new(&rows, false, &[]);
            let lines = frame_grouped(&rows, [1, 0, 0], Some(Selection::Row(0)), &[false; 1],
                false, None, "model", "", "/repo", 60, 30, false, Some(&theme), &groups, false, None, true);
            let heading = lines.iter().find(|line| line_text(line) == NEEDS).unwrap();
            assert!(!heading.spans[1].style.add_modifier.contains(Modifier::BOLD));
            let line = lines.iter().find(|line| line.spans.iter().any(|span| span.content == " job")).unwrap();
            assert_eq!(line.spans[2].style, Style::default());
        }
    }

    #[test]
    fn selected_heading_padding_and_pinned_membership_keep_distinct_styles() {
        let theme = Theme::for_name("dark");
        let rows = [ViewRow {
            id: "a".into(), state: "blocked".into(), cwd: "/repo".into(), name: "job".into(),
            detail: "waiting".into(), prs: 0, pr_id: None, age_ms: 0, updated_age_ms: 0, order: 0.0, state_order: 0.0, needs: None,
            listing: 0, busy: false, pr: Default::default(), record: Default::default(), tail: None,
        }];
        for repository in [false, true] {
            let groups = Groups::new(&rows, repository, &["a".into()]);
            let render = |selection, focused, theme| frame_grouped(&rows, [1, 0, 0], selection, &[false; 4],
                false, None, "model", "", "/repo", 60, 30, false, theme, &groups, repository, None, focused);
            // Every heading sits in the two-column pointer gutter (`Zh`).
            let lines = render(Some(Selection::Group(0)), false, Some(&theme));
            let heading = lines.iter().find(|line| line.spans.get(1).is_some_and(|span| span.content == "Pinned")).unwrap();
            assert_eq!(heading.spans[0].content, "❯ ");
            assert_eq!(heading.spans[1].style.fg, Some(theme.suggestion));
            assert!(heading.spans[1].style.add_modifier.contains(Modifier::BOLD));
            assert_eq!(heading.spans[2].content.len(), 52);
            assert_eq!(heading.spans[2].style, Style::default());
            let lines = render(Some(Selection::Row(0)), false, Some(&theme));
            let heading = lines.iter().find(|line| line_text(line) == "  Pinned").unwrap();
            assert!(!heading.spans[1].style.add_modifier.contains(Modifier::BOLD), "a lone heading is never emphasised");
            let lines = render(Some(Selection::Row(0)), true, Some(&theme));
            let heading = lines.iter().find(|line| line_text(line) == "  Pinned").unwrap();
            assert!(!heading.spans[1].style.add_modifier.contains(Modifier::BOLD));
            let lines = render(Some(Selection::Group(0)), false, None);
            let heading = lines.iter().find(|line| line.spans[0].content == "❯ Pinned").unwrap();
            assert_eq!(heading.spans.len(), 1);
            assert_eq!(heading.spans[0].style.bg, None);
        }
    }

    #[test]
    fn draft_projection_tracks_find_transfer_clear_and_blocked_collapse() {
        let rows = [ViewRow {
            id: "a".into(), state: "blocked".into(), cwd: "/repo".into(), name: "job".into(),
            detail: String::new(), prs: 0, pr_id: None, age_ms: 0, updated_age_ms: 0, order: 0.0, state_order: 0.0, needs: None,
            listing: 0, busy: false, pr: Default::default(), record: Default::default(), tail: None,
        }];
        let groups = Groups::new(&rows, false, &[]);
        let mut editor = Editor::default();
        assert_eq!(draft_projection(&Panel::Normal, &editor, &groups, &[false]), ("".into(), false));
        assert_eq!(draft_projection(&Panel::Find(Editor { text: "n:".into(), cursor: 2 }), &editor, &groups, &[false]), ("n:".into(), false));
        editor.insert("main");
        assert_eq!(draft_projection(&Panel::Find(Editor { text: "n:main".into(), cursor: 6 }), &Editor::default(), &groups, &[false]), ("n:main".into(), false));
        assert_eq!(draft_projection(&Panel::Normal, &editor, &groups, &[false]), ("main".into(), false));
        editor = Editor::default();
        assert_eq!(draft_projection(&Panel::Normal, &editor, &groups, &[true]), ("".into(), true));
        assert_eq!(draft_projection(&Panel::Normal, &editor, &groups, &[]), ("".into(), false));
    }

    #[test]
    fn failed_draft_write_does_not_advance_saved_state() {
        let mut saved = (String::new(), false);
        let next = ("n:main".to_string(), false);
        let mut dirty = false;
        update_saved_draft(&mut saved, &mut dirty, false, next.clone(), |_, _| panic!("idle must not write")).unwrap();
        assert_eq!(saved, ("".to_string(), false));
        dirty = true;
        assert!(update_saved_draft(&mut saved, &mut dirty, false, next.clone(), |_, _| Err("disk unavailable".into())).is_err());
        assert!(dirty);
        assert_eq!(saved, ("".to_string(), false));
        update_saved_draft(&mut saved, &mut dirty, false, next.clone(), |query, blocked| {
            assert_eq!((query, blocked), ("n:main", false));
            Ok(())
        }).unwrap();
        assert!(!dirty);
        assert_eq!(saved, next);
        dirty = true;
        update_saved_draft(&mut saved, &mut dirty, false, next.clone(), |_, _| panic!("unchanged draft must not be written")).unwrap();
        assert!(!dirty);
        saved = (String::new(), true);
        dirty = true;
        let mut called = false;
        update_saved_draft(&mut saved, &mut dirty, true, (String::new(), true), |query, blocked| {
            called = true;
            assert_eq!((query, blocked), ("", true));
            Ok(())
        }).unwrap();
        assert!(called);
        assert!(!dirty);
    }

    #[test]
    fn selected_collapsed_needs_count_is_dim() {
        let theme = Theme::for_name("dark");
        let rows = [ViewRow {
            id: "a".into(), state: "blocked".into(), cwd: "/repo".into(), name: "job".into(),
            detail: String::new(), prs: 0, pr_id: None, age_ms: 0, updated_age_ms: 0, order: 0.0, state_order: 0.0, needs: None,
            listing: 0, busy: false, pr: Default::default(), record: Default::default(), tail: None,
        }];
        let groups = Groups::new(&rows, false, &[]);
        let lines = frame_grouped(&rows, [1, 0, 0], Some(Selection::Group(0)), &[true],
            false, None, "model", "", "/repo", 60, 30, false, Some(&theme), &groups, false, None, false);
        let heading = lines.iter().find(|line| line.spans.first().is_some_and(|span| span.content == "❯ ")).unwrap();
        assert_eq!(heading.spans[0].style.fg, Some(theme.suggestion));
        assert!(!heading.spans[0].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(heading.spans[1].content, "Needs input ");
        assert_eq!(heading.spans[2].content, "1");
        assert_eq!(heading.spans[2].style.fg, Some(theme.dim));
        assert_eq!(heading.spans[2].style.bg, None);
        assert!(heading.spans[2].style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn find_prefix_and_mode_hints_preserve_cell_styles_and_input_caret() {
        let theme = Theme::for_name("dark");
        let mut editor = Editor::default();
        editor.insert("n:query");
        editor.cursor = 2;
        for palette in [Some(&theme), None] {
            let dim = palette.map_or_else(|| Style::default().add_modifier(Modifier::DIM), Theme::dim_style);
            let line = find_line(&editor, 60, palette);
            let area = ratatui::layout::Rect::new(0, 0, 60, 1);
            let mut buffer = ratatui::buffer::Buffer::empty(area);
            ratatui::widgets::Widget::render(Paragraph::new(line), area, &mut buffer);
            assert_eq!(buffer[(0, 0)].symbol(), "⌕");
            assert_eq!(buffer[(0, 0)].fg, dim.fg.unwrap_or(Color::Reset));
            assert_eq!(buffer[(1, 0)].fg, Color::Reset);
            let accent = palette.map_or(Color::Reset, |theme| theme.suggestion);
            assert_eq!(buffer[(2, 0)].fg, accent);
            assert_eq!(buffer[(3, 0)].fg, accent);
            assert!(buffer[(4, 0)].modifier.contains(Modifier::REVERSED));
            for hint in ["  enter to save · esc to cancel", "  enter to open · esc to clear",
                "  enter to create · esc twice to clear · ctrl+f to find"] {
                let line = footer_line(hint[2..].split(" · ").map(|item| Span::raw(item.to_string())).collect(), 60, palette);
                assert_eq!(line.spans[0].content, "  ");
                assert_eq!(line.spans[1].style, dim);
                assert_eq!(line.spans[1].content, &hint[2..]);
            }
        }
    }

    #[test]
    fn rename_dims_placeholder_and_places_hidden_cursor_at_footer() {
        let theme = Theme::for_name("dark");
        let rows = [ViewRow {
            id: "a".into(), state: "blocked".into(), cwd: "/repo".into(), name: "job".into(),
            detail: "waiting".into(), prs: 0, pr_id: None, age_ms: 0, updated_age_ms: 0, order: 0.0, state_order: 0.0, needs: None,
            listing: 0, busy: false, pr: Default::default(), record: Default::default(), tail: None,
        }];
        let groups = Groups::new(&rows, false, &[]);
        let mut editor = Editor::default();
        editor.insert("job");
        editor.key(KeyCode::Home);
        for height in [24, 30] {
            for palette in [Some(&theme), None] {
                let lines = frame_grouped(&rows, [1, 0, 0], Some(Selection::Row(0)), &[false; 3],
                    false, None, "model", "", "/repo", 60, height, false, palette, &groups, false,
                    Some(("a", &editor)), false);
                let placeholder = &lines[lines.len() - 3];
                assert_eq!(placeholder.spans.len(), 1);
                assert_eq!(placeholder.spans[0].content, format!("❯ {PLACEHOLDER}"));
                let dim = palette.map_or_else(|| Style::default().add_modifier(Modifier::DIM), Theme::dim_style);
                assert_eq!(placeholder.spans[0].style, dim);
                assert!(lines.iter().any(|line| line.spans.iter().any(|span|
                    span.content == "j" && span.style.add_modifier.contains(Modifier::REVERSED))));
                assert_eq!(rename_cursor_position(&lines), Some((0, height - 1)));
            }
        }
        assert_eq!(rename_cursor_position(&[]), None);
    }

    #[test]
    fn placeholder_caret_uses_its_rendered_position() {
        let theme = Theme::for_name("dark");
        let lines = frame(&[], [0; 3], None, &[false; 3], false, None,
            "model", "", "/repo", 60, 30, false, Some(&theme));
        let row = lines.iter().position(|line| line.spans.iter().any(|span| span.content == "d")).unwrap();
        assert_eq!(input_caret_position(&lines, true), Some((2, row)));
        let monochrome = frame(&[], [0; 3], None, &[false; 3], false, None,
            "model", "", "/repo", 60, 30, false, None);
        let row = monochrome.iter().position(|line| line.spans.first().is_some_and(|span|
            span.content.strip_prefix("❯ ") == Some(PLACEHOLDER))).unwrap();
        assert_eq!(input_caret_position(&monochrome, true), Some((2, row)));
        assert_eq!(input_caret_position(&monochrome, false), None);
    }

    #[test]
    fn rename_keeps_detail_column_for_long_and_short_names() {
        let theme = Theme::for_name("dark");
        for name in ["job".to_string(), "x".repeat(40), "漢".repeat(20)] {
            let rows = [ViewRow {
                id: "a".into(), state: "blocked".into(), cwd: "/repo".into(), name: name.clone(),
                detail: "waiting".into(), prs: 0, pr_id: None, age_ms: 0, updated_age_ms: 0, order: 0.0, state_order: 0.0, needs: None,
                listing: 0, busy: false, pr: Default::default(), record: Default::default(), tail: None,
            }];
            let groups = Groups::new(&rows, false, &[]);
            let mut editor = Editor::default();
            editor.insert(&name);
            let render = |rename| frame_grouped(&rows, [1, 0, 0], Some(Selection::Row(0)), &[false; 1],
                false, None, "model", "", "/repo", 60, 30, false, Some(&theme), &groups, false, rename, false);
            let detail_column = |lines: Vec<Line<'static>>| lines.iter()
                .map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>())
                .find_map(|line| line.find("waiting").map(|index| line[..index].width())).unwrap();
            assert_eq!(detail_column(render(None)), detail_column(render(Some(("a", &editor)))));
        }
    }

    #[test]
    fn selected_group_uses_theme_palette_and_row_footer_shows_shortcuts_when_it_fits() {
        let theme = Theme::for_name("dark");
        let selected = selected_style(Style::default(), Some(&theme));
        assert_eq!(selected.fg, Some(theme.suggestion));
        assert_eq!(selected.bg, None);
        assert!(selected.add_modifier.contains(Modifier::BOLD));
        let row = ViewRow {
            id: "a".into(), state: "blocked".into(), cwd: String::new(), name: "a".into(),
            detail: String::new(), prs: 0, pr_id: None, age_ms: 0, updated_age_ms: 0, order: 0.0, state_order: 0.0, needs: None,
            listing: 0, busy: false, pr: Default::default(), record: Default::default(), tail: None,
        };
        let rows = [row];
        assert_eq!(hints("haiku", Some(Selection::Row(0)), &rows, &[false; 3], None, 100),
            "haiku · enter to open · space to reply · ctrl+x to remove · ? for shortcuts");
        assert_eq!(hints("haiku", Some(Selection::Row(0)), &rows, &[false; 3], None, 60),
            "haiku · enter to open · space to reply · ? for shortcuts");
        assert_eq!(hints("haiku", Some(Selection::Row(0)), &rows, &[false; 3], None, 54),
            "haiku · enter to open · ? for shortcuts");
        // `truncate-end`: what does not fit is cut with `…`.
        let chrome = Chrome { chip: vec![Span::raw("haiku")], ..Chrome::default() };
        let footer = |width| line_text(&footer_line(hint_actions(&chrome, Some(Selection::Row(0)), &rows, &[false; 3], None, width, None), width, None));
        assert_eq!(footer(58), "  haiku · enter to open · space to reply · ? for shortcuts");
        assert_eq!(footer(57), "  haiku · enter to open · space to reply · ? for shortcu…");
    }

    #[test]
    fn draft_line_and_word_edits_keep_the_order_of_successive_cuts() {
        let mut editor = Editor::default();
        editor.insert("first\none a/b.test   \nlast");
        let mut ring = None;
        editor.cursor = "first\none ".len();
        editor.control('e', 12, &mut ring, false);
        assert!(editor.control('w', 12, &mut ring, false));
        assert_eq!(editor.text, "first\none \nlast");
        assert!(editor.control('k', 12, &mut ring, true));
        assert!(editor.control('k', 12, &mut ring, true));
        assert_eq!(editor.text, "first\none ");
        editor.control('y', 12, &mut ring, false);
        assert_eq!(editor.text, "first\none a/b.test   \nlast");
    }

    #[test]
    fn grapheme_editing_and_reply_width_preserve_user_text() {
        let mut editor = Editor::default();
        editor.insert("a👩‍💻e\u{301}z");
        editor.key(KeyCode::Left);
        editor.key(KeyCode::Backspace);
        assert_eq!(editor.text, "a👩‍💻z");
        editor.key(KeyCode::Backspace);
        assert_eq!(editor.text, "az");
        editor.key(KeyCode::Home);
        editor.insert("long text ");
        editor.key(KeyCode::Home);
        let line = editor_line(&editor, 8);
        assert!(line.spans.iter().map(|span| span.content.as_ref().width()).sum::<usize>() <= 8);
        editor.insert("\n\n\n\n\n\n\n\n");
        editor.key(KeyCode::Home);
        let line = editor_line(&editor, 8);
        assert!(line.spans.iter().map(|span| span.content.as_ref().width()).sum::<usize>() <= 8);
        let mut multiline = Editor::default();
        multiline.insert("e\u{301}\r\n👩‍💻\nx");
        multiline.key(KeyCode::Home);
        multiline.key(KeyCode::Right);
        assert_eq!(multiline.cursor, "é".len());
        multiline.key(KeyCode::Delete);
        assert_eq!(multiline.text, "é👩‍💻\nx");
        multiline.key(KeyCode::Right);
        multiline.key(KeyCode::Delete);
        assert_eq!(multiline.text, "é👩‍💻x");
        assert_eq!(reply_lines("abcdefghij", 4), ["abcd", "efgh", "ij"]);
    }

    #[test]
    fn soft_wrap_boundary_moves_in_the_requested_direction() {
        let mut editor = Editor::default();
        editor.insert("abcdefghijk");
        editor.cursor = editor.visual_row(9, true).start;
        assert_eq!(editor.cursor, 8);
        assert_eq!(editor.visual_row(9, false).end, 11);
        let mut ring = None;
        assert!(editor.control('u', 9, &mut ring, false));
        assert_eq!(editor.text, "ijk");
        assert_eq!(ring.as_deref(), Some("abcdefgh"));
    }

    #[test]
    fn composer_preserves_multiline_nfc_and_grapheme_caret() {
        let mut editor = Editor::default();
        editor.insert("FLEET_LINE_A_7D39");
        editor.insert("\n");
        editor.insert("漢字 e\u{301} A\u{30a}");
        assert_eq!(editor.text, "FLEET_LINE_A_7D39\n漢字 é Å");
        let lines = composer_lines(&editor, 60, 10, None, &suggest::Mentions::default());
        let plain: Vec<String> = lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect();
        assert_eq!(plain[0], "❯ FLEET_LINE_A_7D39");
        assert_eq!(plain[1], "漢字 é Å ");
        editor.key(KeyCode::Left);
        editor.key(KeyCode::Backspace);
        assert_eq!(editor.text, "FLEET_LINE_A_7D39\n漢字 éÅ");
        let lines = composer_lines(&editor, 60, 10, None, &suggest::Mentions::default());
        assert!(lines[1].spans.iter().any(|span| span.content == "Å" && span.style.add_modifier.contains(Modifier::REVERSED)));
        let mut joined = Editor::default();
        joined.insert("👩💻");
        joined.key(KeyCode::Left);
        joined.insert("\u{200d}");
        assert_eq!(joined.cursor, joined.text.len());
        joined.key(KeyCode::Backspace);
        assert!(joined.text.is_empty());
        let mut full = Editor::default();
        full.insert("12345678\nx");
        full.key(KeyCode::Home);
        for _ in 0..8 { full.key(KeyCode::Right); }
        let lines = composer_lines(&full, 10, 5, None, &suggest::Mentions::default());
        let (col, _) = caret_position(&lines).unwrap();
        assert!(col < 10);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1].spans.iter().map(|span| span.content.as_ref()).collect::<String>(), "x");
    }

    #[test]
    fn command_colour_stops_at_the_argument_and_preserves_the_caret() {
        let theme = Theme::for_name("dark");
        let editor = Editor { text: "/model hi".into(), cursor: 4 };
        let lines = composer_lines(&editor, 30, 4, Some(&theme), &suggest::Mentions::default());
        let buffer = drawn(&lines, ratatui::layout::Rect::new(0, 0, 30, 1));
        assert_eq!(buffer[(6, 0)].fg, theme.suggestion);
        assert!(buffer[(6, 0)].modifier.contains(Modifier::REVERSED));
        assert_eq!(buffer[(7, 0)].fg, theme.suggestion);
        assert_eq!(buffer[(9, 0)].fg, Color::Reset);
    }

    #[test]
    fn find_filters_indices_case_insensitively_and_preserves_group_order() {
        let row = |id: &str, name: &str, intent: &str, state: &str| ViewRow {
            id: id.into(), name: name.into(), state: state.into(), cwd: "/repo".into(),
            detail: String::new(), prs: 0, pr_id: None, age_ms: 0, updated_age_ms: 0, order: 0.0, state_order: 0.0, needs: None,
            listing: 0, busy: false, pr: Default::default(),
            record: agentview::RowRecord {
                name: (!name.is_empty()).then(|| name.to_lowercase()), intent: intent.to_lowercase(), ..Default::default()
            },
            tail: None,
        };
        let rows = vec![row("a", "main-poppay", "", "blocked"), row("b", "On latest main", "", "blocked"),
            row("c", "other", "fix the MAIN loop", "failed"), row("d", "main", "", "done"), row("e", "", "unrelated", "failed")];
        let mut groups = Groups::new(&rows, false, &[]);
        let terms = groups.filter(&rows, "n:MaIn");
        assert_eq!(groups.members[0], [0, 1]);
        assert_eq!(groups.members[2], [2, 3]);
        assert_eq!(groups.find_home(&rows, &terms), Some(Selection::Row(3)));
        assert!(selectable_grouped(&groups, &[true; 3]).contains(&Selection::Row(0)));
        let mut text = Groups::new(&rows, false, &[]);
        text.filter(&rows, "n:main loop");
        assert_eq!(text.members.concat(), [2]);
        let mut empty = Groups::new(&rows, false, &[]);
        let terms = empty.filter(&rows, "absent");
        assert!(selectable_grouped(&empty, &[false; 3]).is_empty());
        assert!(empty.find_home(&rows, &terms).is_none());
    }

    #[test]
    fn find_terms_filter_by_template_state_output_pull_request_and_url() {
        let row = |state: &str, record: agentview::RowRecord| ViewRow {
            id: "x".into(), name: String::new(), state: state.into(), cwd: "/repo".into(),
            detail: String::new(), prs: 0, pr_id: None, age_ms: 0, updated_age_ms: 0, order: 0.0, state_order: 0.0, needs: None,
            listing: 0, busy: false, pr: Default::default(), record, tail: None,
        };
        let rows = vec![
            row("blocked", agentview::RowRecord { template: "claude".into(), state: "blocked".into(),
                children: vec![("41".into(), "https://github.com/o/r/pull/41".into())], ..Default::default() }),
            row("working", agentview::RowRecord { template: "reviewer".into(), state: "running".into(),
                outputs: vec!["Opened https://github.com/o/r/pull/412".into()], intent_text: "see https://x.dev/T".into(), ..Default::default() }),
        ];
        let kept = |query: &str| {
            let mut groups = Groups::new(&rows, false, &[]);
            groups.filter(&rows, query);
            groups.members.concat()
        };
        assert_eq!(kept(" a:REV"), [1]);
        assert_eq!(kept(" s:needs"), [0]);
        assert_eq!(kept(" s:act"), [1]);
        assert_eq!(kept(" o:opened"), [1]);
        assert_eq!(kept(" o:"), [1]);
        assert_eq!(kept(" #41"), [0]);
        assert_eq!(kept(" https://github.com/o/r/pull/412"), [1]);
        assert_eq!(kept(" https://x.dev/T"), [1]);
        assert!(kept(" https://x.dev/t").is_empty());
        assert_eq!(kept(" OPENED"), [1]);
    }

    #[test]
    fn preview_fits_question_wait_input_and_reply_error() {
        let row = ViewRow {
            id: "a".into(), state: "blocked".into(), cwd: String::new(), name: "a".into(),
            detail: "detail".into(), prs: 0, pr_id: None, age_ms: 0, updated_age_ms: 0, order: 0.0, state_order: 0.0,
            needs: Some("abcdefghijklmnopqrst".into()),
            listing: 0, busy: false, pr: Default::default(), record: Default::default(), tail: None,
        };
        let lines = reply_box(&row, &Editor::default(), 12, 8, None, "send failed", true, &PeekView::default());
        let text: Vec<String> = lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect();
        assert_eq!(lines.len(), 8);
        assert!(text.iter().any(|line| line.contains("  waiti…")));
        assert!(text.iter().any(|line| line.contains("send fa…")));
        assert!(text.last().is_some_and(|line| line.starts_with("  enter to")));
        let detail = ViewRow { needs: None, ..row };
        let lines = reply_box(&detail, &Editor::default(), 60, 30, None, "", false, &PeekView::default());
        let text: Vec<String> = lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect();
        assert_eq!(text.len(), 6);
        assert!(!text.iter().any(|line| line.contains("waiting")));
        assert_eq!(text[5], "  enter to open · space to close · ctrl+x to remove");
        let safe = ViewRow { record: agentview::RowRecord { safe_mode: true, ..Default::default() }, ..detail };
        let lines = reply_box(&safe, &Editor::default(), 60, 30, None, "", false, &PeekView::default());
        let text: Vec<String> = lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect();
        assert!(text.iter().any(|line| line.contains("  safe mode · customizations are off ")));
        let waiting = ViewRow { needs: Some("q".into()), ..safe };
        let lines = reply_box(&waiting, &Editor::default(), 60, 30, None, "", false, &PeekView::default());
        let text: Vec<String> = lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect();
        assert!(text.iter().any(|line| line.contains(&format!("  waiting {} · safe mode · customizations are off", age_text(0)))));
    }

    #[test]
    fn help_grid_grows_columns_until_they_fit() {
        let items: Vec<String> = ["ctrl+r to rename", "ctrl+f to find", "esc to quit", "? to close"].map(String::from).to_vec();
        let dim = Style::default().add_modifier(Modifier::DIM);
        let text = |lines: Vec<Line<'static>>| lines.iter()
            .map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>()).collect::<Vec<_>>();
        let lines = help_grid(&items, 100, dim);
        assert_eq!(lines[0].spans[0].style, Style::default());
        assert_eq!(lines[0].spans[1].style, dim);
        assert_eq!(lines[0].spans[2].style, Style::default());
        assert_eq!(text(lines), vec!["  ctrl+r to rename    ? to close", "  ctrl+f to find", "  esc to quit"]);
        assert_eq!(help_grid(&items, 20, dim).len(), 4);
    }

    #[test]
    fn reorder_swaps_neighbour_keys_and_numbers_ties() {
        let row = |id: &str, state: &str, order: f64, state_order: f64| ViewRow {
            id: id.into(), state: state.into(), cwd: "/repo".into(), name: id.into(),
            detail: String::new(), prs: 0, pr_id: None, age_ms: 0, updated_age_ms: 0, order, state_order, needs: None,
            listing: 0, busy: false, pr: Default::default(), record: Default::default(), tail: None,
        };
        let rows = vec![row("a", "blocked", 1.0, 30.0), row("b", "blocked", 2.0, 20.0), row("c", "blocked", 3.0, 20.0), row("d", "done", 4.0, 9.0)];
        let groups = Groups::new(&rows, false, &[]);
        let collapsed = [false; 3];
        assert_eq!(reorder(&groups, &collapsed, &rows, 1, true, false),
            Some((vec![("b".into(), 30.0), ("a".into(), 20.0)], true)));
        assert_eq!(reorder(&groups, &collapsed, &rows, 1, false, false),
            Some((vec![("a".into(), 0.0), ("b".into(), 2.0), ("c".into(), 1.0)], true)));
        assert_eq!(reorder(&groups, &collapsed, &rows, 0, true, false), None);
        assert_eq!(reorder(&groups, &collapsed, &rows, 2, false, false), None);
        let directory = Groups::new(&rows, true, &[]);
        assert_eq!(reorder(&directory, &[false], &rows, 3, true, true),
            Some((vec![("d".into(), 3.0), ("c".into(), 4.0)], false)));
    }

    #[test]
    fn help_items_follow_focus_pin_and_view() {
        let row = ViewRow {
            id: "a".into(), state: "blocked".into(), cwd: "/repo".into(), name: "a".into(),
            detail: String::new(), prs: 0, pr_id: None, age_ms: 0, updated_age_ms: 0, order: 0.0, state_order: 0.0, needs: None,
            listing: 0, busy: false, pr: Default::default(), record: Default::default(), tail: None,
        };
        let jump = format!("{}+↑/↓ to jump groups", if cfg!(target_os = "macos") { "opt" } else { "alt" });
        let jump = jump.as_str();
        let context = HelpContext { focused: Some(&row), pinned: false, directory: false, mention: true, start_and_open: false, alt_open: 3, finished: false };
        assert_eq!(help_items(&context), [
            "ctrl+r to rename", "ctrl+f to find", jump, "ctrl+s to switch views",
            "ctrl+j for newline", "@ to mention", "ctrl+t to pin to top", "alt+1-3 to open", "ctrl+x to stop",
            "esc to quit", "? to close",
        ]);
        let header = HelpContext { focused: None, pinned: false, directory: true, mention: false, start_and_open: false, alt_open: 1, finished: false };
        assert_eq!(help_items(&header), [
            "ctrl+f to find", jump, "ctrl+s to switch views", "ctrl+j for newline",
            "alt+1 to open", "esc to quit", "? to close",
        ]);
    }

    #[test]
    fn delete_confirmation_is_consumed_and_bound_to_the_same_row() {
        let mut pending = None;
        assert!(!confirm_delete(&mut pending, "a"));
        pending = Some(DeleteTarget::Row { id: "a".into(), just_killed: false, held: None });
        assert!(confirm_delete(&mut pending, "a"));
        assert!(!confirm_delete(&mut pending, "a"));
        pending = Some(DeleteTarget::Row { id: "a".into(), just_killed: true, held: Some(0) });
        assert!(!confirm_delete(&mut pending, "b"));
        assert!(!confirm_delete(&mut pending, "a"));
    }

    #[test]
    fn delete_confirmation_is_shown_only_for_the_pending_row() {
        let row = |id: &str| ViewRow {
            id: id.into(), state: "blocked".into(), cwd: String::new(), name: id.into(),
            detail: "waiting".into(), prs: 0, pr_id: None, age_ms: 0, updated_age_ms: 0, order: 0.0, state_order: 0.0, needs: None,
            listing: 0, busy: false, pr: Default::default(), record: Default::default(), tail: None,
        };
        let rows = vec![row("a"), row("b")];
        let pending = DeleteTarget::Row { id: "a".into(), just_killed: true, held: Some(0) };
        assert_eq!(hints("", Some(Selection::Row(0)), &rows, &[false; 3], Some(&pending), 80), "ctrl+x to confirm");
        assert_ne!(hints("", Some(Selection::Row(1)), &rows, &[false; 3], Some(&pending), 80), "ctrl+x to confirm");
        let lines = frame(&rows, [2, 0, 0], Some(Selection::Row(0)), &[false; 3], false,
            Some(&pending), "model", "", "", 80, 24, false, None);
        let text: Vec<String> = lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect();
        assert!(text.iter().any(|line| line.contains("stopped · ctrl+x again to remove")));
        assert!(text.iter().any(|line| line.contains("ctrl+x to confirm")));
    }

    #[test]
    fn group_confirmation_binds_members_states_and_selection() {
        let row = |id: &str, state: &str| ViewRow {
            id: id.into(), state: state.into(), cwd: String::new(), name: id.into(),
            detail: "waiting".into(), prs: 0, pr_id: None, age_ms: 0, updated_age_ms: 0, order: 0.0, state_order: 0.0, needs: None,
            listing: 0, busy: false, pr: Default::default(), record: Default::default(), tail: None,
        };
        let members = vec![
            DeleteMember { id: "a".into(), identity: None, state: "stopped".into(), status: None, version: None, action_eligible: true },
            DeleteMember { id: "b".into(), identity: None, state: "blocked".into(), status: None, version: None, action_eligible: true },
        ];
        let rows = vec![row("a", "stopped"), row("b", "blocked"), row("c", "working")];
        assert!(group_matches(0, &members, &rows));
        assert!(!group_matches(0, &members, &[row("a", "stopped"), row("b", "blocked"), row("new", "blocked")]));
        assert!(!group_matches(0, &members, &[row("a", "working"), row("b", "blocked")]));
        assert!(!group_matches(0, &members, &[row("a", "stopped")]));
        assert!(hints("", Some(Selection::Group(0)), &rows, &[false; 3], None, 80).contains("ctrl+x to remove all"));
        assert!(!hints("", None, &rows, &[false; 3], None, 80).contains("ctrl+x to remove all"));
        let target = DeleteTarget::Group { group: 0, members, valid: true, deferred_stop: false };
        assert!(target.selected(Some(Selection::Group(0)), &rows));
        assert!(!target.selected(Some(Selection::Group(1)), &rows));
        assert!(!target.selected(Some(Selection::Row(1)), &rows));
        assert!(target.contains(&rows[0]) && target.contains(&rows[1]));
        assert!(!target.contains(&rows[2]));
        let displayed = vec![row("a", "blocked"), row("b", "blocked"), row("c", "working")];
        let lines = frame(&displayed, [2, 1, 0], Some(Selection::Group(0)), &[false; 3], false,
            Some(&target), "model", "", "", 80, 24, false, None);
        let text: Vec<String> = lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect();
        assert_eq!(text.iter().filter(|line| line.contains("ctrl+x again to remove")).count(), 2);
        assert!(text.iter().any(|line| line.contains("ctrl+x to confirm")));
    }

    #[test]
    fn filtered_group_confirmation_marks_the_frozen_unfiltered_cohort() {
        let row = |id: &str| ViewRow {
            id: id.into(), state: "blocked".into(), cwd: String::new(), name: id.into(),
            detail: "waiting".into(), prs: 0, pr_id: None, age_ms: 0, updated_age_ms: 0, order: 0.0, state_order: 0.0, needs: None,
            listing: 0, busy: false, pr: Default::default(),
            record: agentview::RowRecord { name: Some(id.into()), ..Default::default() },
            tail: None,
        };
        let rows = vec![row("a"), row("b")];
        let mut filtered = Groups::new(&rows, false, &[]);
        filtered.filter(&rows, "a");
        let key = &filtered.keys[0];
        let members: Vec<_> = rows.iter().enumerate().filter(|(_, row)| group_key_matches(key, row, &[]))
            .map(|(index, row)| DeleteMember { id: row.id.clone(), identity: None, state: row.state.clone(), status: None, version: None,
                action_eligible: filtered.members[0].contains(&index) })
            .collect();
        assert_eq!(filtered.members[0], [0]);
        assert_eq!(members.len(), 2);
        assert!(grouped_members_match(key, &members, &rows, &[]));
        assert!(!grouped_members_match(key, &members, &[row("a"), row("b"), row("new")], &[]));
        let pending = DeleteTarget::Group { group: 0, members, valid: true, deferred_stop: true };
        let render = |groups: &Groups| frame_grouped(&rows, [2, 0, 0], Some(Selection::Group(0)),
            &[false; 3], false, Some(&pending), "model", "", "", 80, 24, false, None, groups, false, None, false);
        let count = |lines: Vec<Line<'static>>| lines.iter().filter(|line|
            line.spans.iter().map(|span| span.content.as_ref()).collect::<String>().contains("ctrl+x again to remove")).count();
        assert_eq!(count(render(&filtered)), 1);
        assert_eq!(count(render(&Groups::new(&rows, false, &[]))), 2);
        assert_eq!(hints("haiku", Some(Selection::Group(0)), &rows, &[false; 3], Some(&pending), 80),
            "ctrl+x to confirm");
        let DeleteTarget::Group { members, .. } = &pending else { panic!("expected group target") };
        let mut visited = Vec::new();
        let (removed, errors) = group_evict(members, &Panel::Find(Editor::default()), |member, _| {
            visited.push(member.id.clone());
            Ok(())
        });
        assert_eq!(visited, ["a"]);
        assert_eq!(removed, ["a"]);
        assert!(errors.is_empty());
        let mut visited = Vec::new();
        let (removed, errors) = group_evict(members, &Panel::Normal, |member, _| {
            visited.push(member.id.clone());
            Ok(())
        });
        assert_eq!(visited, ["a", "b"]);
        assert_eq!(removed, ["a", "b"]);
        assert!(errors.is_empty());
    }

    #[test]
    fn group_action_reports_each_failure_and_keeps_successes() {
        let members: Vec<_> = ["a", "b", "c"].into_iter().map(|id| DeleteMember {
            id: id.into(), identity: None, state: "blocked".into(), status: None, version: None, action_eligible: true,
        }).collect();
        let mut visited = Vec::new();
        let (successes, errors) = group_action(&members, |member| {
            visited.push(member.id.clone());
            if member.id == "b" { Err("b refused".into()) } else { Ok(()) }
        });
        assert_eq!(visited, ["a", "b", "c"]);
        assert_eq!(successes, ["a", "c"]);
        assert_eq!(errors, ["b refused"]);
    }

    #[test]
    fn guarded_group_eviction_stops_after_refusal_and_reports_partial_removal() {
        let members: Vec<_> = ["a", "b", "c"].into_iter().map(|id| DeleteMember {
            id: id.into(), identity: None, state: "blocked".into(), status: None, version: None, action_eligible: true,
        }).collect();
        let mut visited = Vec::new();
        let (removed, errors) = group_evict(&members, &Panel::Find(Editor::default()), |member, removed| {
            visited.push((member.id.clone(), removed.to_vec()));
            if member.id == "b" { Err("refused".into()) } else { Ok(()) }
        });
        assert_eq!(visited, [(String::from("a"), vec![]), (String::from("b"), vec![String::from("a")])]);
        assert_eq!(removed, ["a"]);
        assert_eq!(errors, ["refused"]);
    }

    #[test]
    fn group_removal_continues_refusals_but_stops_on_changed_membership() {
        let members: Vec<_> = ["a", "b", "c", "d"].into_iter().map(|id| DeleteMember {
            id: id.into(), identity: None, state: "blocked".into(), status: None, version: None, action_eligible: true,
        }).collect();
        let mut visited = Vec::new();
        let (removed, errors) = group_remove(&members, |member, _| {
            visited.push(member.id.clone());
            match member.id.as_str() {
                "a" => Err(crate::bg::RemoveError::Other("a refused".into())),
                "c" => Err(crate::bg::RemoveError::Changed("c changed".into())),
                _ => Ok(()),
            }
        });
        assert_eq!(visited, ["a", "b", "c"]);
        assert_eq!(removed, ["b"]);
        assert_eq!(errors, ["a refused", "c changed", "Not removed d: the group changed."]);
    }

    #[test]
    fn group_errors_can_be_paged_without_losing_failures() {
        let errors = "a refused\nb refused\nc refused\nd refused";
        let (first, start, total) = status_page(errors, 40, 8, 0);
        assert_eq!((first, start, total), (vec![String::from("a refused"), String::from("b refused")], 0, 4));
        let (last, start, total) = status_page(errors, 40, 8, 2);
        assert_eq!((last, start, total), (vec![String::from("c refused"), String::from("d refused")], 2, 4));
        assert_eq!(status_page(errors, 40, 8, usize::MAX).1, 2);
    }

    #[test]
    fn editor_keeps_utf8_boundaries_through_edits() {
        let mut editor = Editor::default();
        editor.insert("a界b");
        editor.key(KeyCode::Left);
        editor.key(KeyCode::Backspace);
        assert_eq!(editor.text, "ab");
        editor.insert("é");
        editor.key(KeyCode::Home);
        editor.key(KeyCode::Delete);
        assert_eq!(editor.text, "éb");
        assert_eq!(editor.cursor, 0);
    }

    #[test]
    fn completed_state_and_seconds_are_distinct() {
        assert_eq!(group_of_state("done"), 2);
        assert_eq!(group_of_state("working"), 1);
        assert_eq!(age_text(59_999), "59s");
        assert_eq!(age_text(60_000), "1m");
    }

    #[test]
    fn collapsing_a_group_hides_only_its_rows() {
        let row = |id: &str, state: &str| ViewRow {
            id: id.into(), state: state.into(), cwd: String::new(), name: String::new(),
            detail: String::new(), prs: 0, pr_id: None, age_ms: 0, updated_age_ms: 0, order: 0.0, state_order: 0.0, needs: None,
            listing: 0, busy: false, pr: Default::default(), record: Default::default(), tail: None,
        };
        let rows = vec![row("a", "blocked"), row("b", "working"), row("c", "done")];
        let expanded = selectable(&rows, &[false; 3]);
        assert!(expanded == vec![Selection::Group(0), Selection::Row(0), Selection::Group(1),
            Selection::Row(1), Selection::Group(2), Selection::Row(2)]);
        let collapsed = selectable(&rows, &[false, true, false]);
        assert!(!collapsed.contains(&Selection::Row(1)));
        assert!(collapsed.contains(&Selection::Row(0)));
        assert!(collapsed.contains(&Selection::Row(2)));
    }

    #[test]
    fn repository_groups_order_by_creation_and_keep_row_identity() {
        let row = |id: &str, state: &str, path: &str, order: f64| ViewRow {
            id: id.into(), state: state.into(), cwd: path.into(), name: id.into(),
            detail: "detail".into(), prs: 0, pr_id: None, age_ms: 0, updated_age_ms: 0, order, state_order: 0.0, needs: None,
            listing: order as usize, busy: false, pr: Default::default(), record: Default::default(), tail: None,
        };
        let rows = vec![row("later", "blocked", "/repo", 20.0), row("earlier", "done", "/repo", 10.0),
            row("other", "failed", "/other", 0.0), row("tie", "stopped", "/repo", 20.0)];
        let groups = Groups::new(&rows, true, &[]);
        assert_eq!(groups.members[1], vec![1, 0, 3]);
        assert!(selectable_grouped(&groups, &[false, true]) == vec![Selection::Group(0),
            Selection::Row(2), Selection::Group(1)]);
        let lines = frame_grouped(&rows, [1, 0, 3], Some(Selection::Row(0)), &[false; 2],
            false, None, "model", "", "/repo", 80, 30, true, None, &groups, true, None, false);
        let text: Vec<String> = lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect();
        let earlier = text.iter().position(|line| line.contains("earlier")).unwrap();
        let later = text.iter().position(|line| line.contains("later")).unwrap();
        assert!(earlier < later);
        assert!(text[earlier].contains("Done · detail"));
        assert!(text[later].contains("Idle · detail"));
        assert!(selectable_grouped(&Groups::new(&[], true, &[]), &[]).is_empty());
        let remaining = vec![row("later", "blocked", "/repo", 20.0)];
        let regrouped = Groups::new(&remaining, true, &[]);
        assert_eq!(remap_collapsed(&groups, &regrouped, &[false, true]), [true]);
        assert!(matches!(initial_grouped_selection(&remaining, &regrouped), Some(Selection::Group(0)) | Some(Selection::Row(0))));
    }

    #[test]
    fn pinning_regroups_without_changing_row_indices_or_counts() {
        let row = |id: &str, state: &str| ViewRow {
            id: id.into(), state: state.into(), cwd: "/repo".into(), name: id.into(),
            detail: "detail".into(), prs: 0, pr_id: None, age_ms: 0, updated_age_ms: 0, order: 0.0, state_order: 0.0, needs: None,
            listing: 0, busy: false, pr: Default::default(), record: Default::default(), tail: None,
        };
        let rows = vec![row("a", "blocked"), row("b", "blocked"), row("c", "done")];
        let before = Groups::new(&rows, false, &[]);
        let pins = vec!["a".to_string()];
        let pinned = Groups::new(&rows, false, &pins);
        assert!(pinned.keys[0] == GroupKey::Pinned);
        assert_eq!(pinned.members[0], [0]);
        assert_eq!(pinned.members[1], [1]);
        assert_eq!(pinned.members.iter().map(Vec::len).sum::<usize>(), rows.len());
        assert!(selectable_grouped(&pinned, &[false; 4]).contains(&Selection::Row(0)));
        assert!(group_key_matches(&GroupKey::Pinned, &rows[0], &pins));
        assert!(!group_key_matches(&GroupKey::Status(0), &rows[0], &pins));
        let repository = Groups::new(&rows, true, &pins);
        assert!(repository.keys[0] == GroupKey::Pinned);
        assert_eq!(repository.members[0], [0]);
        assert_eq!(repository.members[1], [1, 2]);
        assert!(!group_key_matches(&GroupKey::Repository("/repo".into()), &rows[0], &pins));
        let lines = frame_grouped(&rows, [2, 0, 1], Some(Selection::Row(0)), &[false; 2],
            false, None, "model", "", "/repo", 80, 30, true, None, &repository, true, None, false);
        let text: Vec<String> = lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect();
        let pinned_header = text.iter().position(|line| line == "  Pinned").unwrap();
        let repository_header = text.iter().position(|line| line == "  /repo").unwrap();
        assert!(pinned_header < repository_header);
        assert!(text[pinned_header + 1].contains("Idle · detail"));
        let reverse_pins = vec!["c".to_string(), "a".to_string()];
        let pinned_order = Groups::new(&rows, false, &reverse_pins);
        assert_eq!(pinned_order.members[0], [0, 2]);
        let forward_pins = vec!["a".to_string(), "c".to_string()];
        assert_eq!(Groups::new(&rows, false, &forward_pins).members[0], [0, 2]);
        let restored = Groups::new(&rows, false, &[]);
        assert_eq!(before.members, restored.members);
        assert!(restored.row_group(0) == Some(0));
    }

    #[test]
    fn repository_delete_rejects_moved_or_added_members() {
        let row = |id: &str, path: &str| ViewRow {
            id: id.into(), state: "done".into(), cwd: path.into(), name: id.into(),
            detail: String::new(), prs: 0, pr_id: None, age_ms: 0, updated_age_ms: 0, order: 0.0, state_order: 0.0, needs: None,
            listing: 0, busy: false, pr: Default::default(), record: Default::default(), tail: None,
        };
        let key = GroupKey::Repository("/repo".into());
        let members = vec![DeleteMember { id: "a".into(), identity: None, state: "done".into(), status: None, version: None, action_eligible: true }];
        assert!(grouped_members_match(&key, &members, &[row("a", "/repo")], &[]));
        assert!(!grouped_members_match(&key, &members, &[row("a", "/other")], &[]));
        assert!(!grouped_members_match(&key, &members, &[row("a", "/repo"), row("b", "/repo")], &[]));
    }

    #[test]
    fn group_jump_skips_rows_and_handles_boundaries() {
        let items = [Selection::Group(0), Selection::Row(0), Selection::Row(1),
            Selection::Group(2), Selection::Row(2)];
        assert!(jump_group(&items, Some(Selection::Row(0)), true) == Some(Selection::Group(2)));
        assert!(jump_group(&items, Some(Selection::Row(2)), false) == Some(Selection::Group(2)));
        assert!(jump_group(&items, Some(Selection::Group(2)), false) == Some(Selection::Group(0)));
        let collapsed = [Selection::Group(0), Selection::Row(0), Selection::Group(2)];
        assert!(jump_group(&collapsed, Some(Selection::Group(2)), false) == Some(Selection::Group(0)));
        assert!(jump_group(&collapsed, Some(Selection::Group(2)), true).is_none());
        assert!(jump_group(&items, Some(Selection::Group(0)), false).is_none());
        assert!(jump_group(&[], None, true).is_none());
    }

    #[test]
    fn truncation_respects_terminal_columns() {
        assert_eq!(truncate("a界bc", 4), "a界…");
        assert_eq!(truncate("abc", 0), "");
    }

    #[test]
    fn the_exit_hint_leaves_out_an_origin_the_quit_wont_keep() {
        let row = |id: &str, state: &str| ViewRow {
            id: id.into(), state: state.into(), cwd: String::new(), name: String::new(),
            detail: String::new(), prs: 0, pr_id: None, age_ms: 0, updated_age_ms: 0, order: 0.0, state_order: 0.0, needs: None,
            listing: 0, busy: false, pr: Default::default(), record: Default::default(), tail: None,
        };
        let rows = vec![row("origin", "blocked"), row("b", "working"), row("c", "done")];
        assert_eq!(kept_running(&rows, None), 2);
        assert_eq!(kept_running(&rows, Some("origin")), 1);
        assert_eq!(kept_running(&rows, Some("c")), 2);
    }

    #[test]
    fn quitting_ends_only_an_untouched_empty_fork_the_left_arrow_allowed_to_end() {
        let record = |value: serde_json::Value| value.as_object().cloned().unwrap();
        let empty = record(serde_json::json!({"state": "working", "tempo": "blocked", "template": "bg", "needs": crate::bg::NEEDS_PROMPT,
            "inFlight": {"tasks": 0, "queued": 0, "kinds": []}}));
        assert_eq!(origin_fate(true, false, Some(&empty), false), Fate::Ends);
        assert_eq!(origin_fate(false, false, Some(&empty), false), Fate::Lapses);
        assert_eq!(origin_fate(true, true, Some(&empty), false), Fate::Stays);
        assert_eq!(origin_fate(true, false, Some(&empty), true), Fate::Stays);
        assert_eq!(origin_fate(true, false, None, false), Fate::Unknown);
        let mut named = empty.clone();
        named.insert("name".into(), serde_json::json!("work"));
        assert_eq!(origin_fate(true, false, Some(&named), false), Fate::Stays);
        let mut queued = empty.clone();
        queued.insert("queuedPrompt".into(), serde_json::json!("hi"));
        assert_eq!(origin_fate(true, false, Some(&queued), false), Fate::Lapses);
        let mut bridged = empty.clone();
        bridged.insert("bridgeSessionId".into(), serde_json::json!("b"));
        assert_eq!(origin_fate(true, false, Some(&bridged), false), Fate::Lapses);
        let done = record(serde_json::json!({"state": "done", "tempo": "idle", "template": "bg"}));
        assert_eq!(origin_fate(true, false, Some(&done), false), Fate::Unknown);
    }

    fn view_row(id: &str, state: &str) -> ViewRow {
        ViewRow {
            id: id.into(), state: state.into(), cwd: "/repo".into(), name: id.into(),
            detail: "detail".into(), prs: 0, pr_id: None, age_ms: 0, updated_age_ms: 0, order: 0.0, state_order: 0.0, needs: None,
            listing: 0, busy: false, pr: Default::default(), record: Default::default(), tail: None,
        }
    }

    fn texts(lines: &[Line<'_>]) -> Vec<String> {
        lines.iter().map(line_text).collect()
    }

    #[test]
    fn row_glyphs_follow_zr_and_busy_rows_spin() {
        let mut settled = view_row("a", "done");
        settled.record.state = "done".into();
        settled.record.tempo = "idle".into();
        assert_eq!(glyph(&settled, Motion::default()), "∙");
        settled.record.tempo = "active".into();
        assert_eq!(glyph(&settled, Motion::default()), "✻");
        let mut busy = view_row("b", "working");
        busy.busy = true;
        assert_eq!(glyph(&busy, Motion { elapsed_ms: 4 * 120, ..Motion::default() }), "✻");
        assert_eq!(glyph(&busy, Motion { elapsed_ms: 120, ..Motion::default() }), "✢");
        assert_eq!(glyph(&busy, Motion { reduced: true, ..Motion::default() }), "●");
        let mut looped = view_row("c", "working");
        looped.record.intent_text = "  /LOOP 5m check the build".into();
        assert_eq!(glyph(&looped, Motion::default()), "✢");
        assert_eq!(glyph(&view_row("d", "working"), Motion::default()), "✻");
        let theme = Theme::for_name("dark");
        let stopped = view_row("e", "stopped");
        let line = styled_row_line(&stopped, "stopped", 60, 16, 2, Some(&theme), false, false, false, false, "∙");
        assert_eq!(line.spans[1].style, Style::default().fg(theme.dim));
        let line = styled_row_line(&busy, "working", 60, 16, 2, Some(&theme), true, false, false, false, "✻");
        assert_eq!(line.spans[1].style.fg, Some(theme.suggestion));
        let line = styled_row_line(&busy, "working", 60, 16, 2, Some(&theme), false, false, false, false, "✻");
        assert_eq!(line.spans[1].style, theme.dim_style());
    }

    #[test]
    fn selected_idle_worker_highlights_the_name_but_not_the_glyph_or_result() {
        let theme = Theme::for_name("dark");
        let row = view_row("Session 01", "working");
        let line = styled_row_line(&row, "done", 120, 16, 2, Some(&theme), true, false, false, false, "✻");
        let style = |text: &str| line.spans.iter().find(|span| span.content.trim() == text).unwrap().style;
        assert_eq!(style("Session 01").fg, Some(theme.suggestion));
        for field in ["✻", "done", "0s"] {
            assert_eq!(style(field), theme.dim_style());
        }
    }

    #[test]
    fn the_origin_row_name_is_bold_and_not_dim() {
        let theme = Theme::for_name("dark");
        let row = view_row("a", "blocked");
        let origin = styled_row_line(&row, "x", 60, 16, 2, Some(&theme), false, false, false, true, "✻");
        assert!(origin.spans[2].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(origin.spans[2].style.fg, None);
        let other = styled_row_line(&row, "x", 60, 16, 2, Some(&theme), false, false, false, false, "✻");
        assert!(!other.spans[2].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(other.spans[2].style.fg, Some(theme.dim));
        let focused = styled_row_line(&row, "x", 60, 16, 2, Some(&theme), true, false, false, true, "✻");
        assert_eq!(focused.spans[2].style.fg, Some(theme.suggestion));
        assert!(focused.spans[2].style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn long_names_fill_the_label_column_without_a_wide_screen_shift() {
        let mut row = view_row("a", "blocked");
        row.name = "On latest main can u check and study the parity of agents".into();
        row.detail = "working on it".into();
        let rows = [row];
        let line_at = |width: usize| texts(&frame(&rows, [1, 0, 0], None, &[false; 3], false, None,
            "model", "", "", width, 30, true, None)).into_iter().find(|line| line.contains("On latest")).unwrap();
        assert!(line_at(100).starts_with("  ✻ On latest main can u check and study th…  working on it"));
        assert!(line_at(140).starts_with("  ✻ On latest main can u check and study the pari…  working on it"));
        assert!(line_at(160).starts_with("  ✻ On latest"));
    }

    #[test]
    fn headings_sit_in_the_gutter_and_folders_are_tildified() {
        assert!(REVIEW.starts_with("  ") && NEEDS.starts_with("  "));
        let Some(home) = layout::home() else { return };
        let mut row = view_row("a", "blocked");
        row.cwd = format!("{home}/proj/x");
        let rows = [row];
        let groups = Groups::new(&rows, true, &[]);
        let lines = frame_grouped(&rows, [1, 0, 0], None, &[false], false, None, "model", "", "/repo", 80, 30, true, None, &groups, true, None, false);
        assert!(texts(&lines).iter().any(|line| line == "  ~/proj/x"));
        let lines = frame_grouped(&rows, [1, 0, 0], None, &[true], false, None, "model", "", "/repo", 80, 30, true, Some(&Theme::for_name("dark")), &groups, true, None, false);
        let heading = lines.iter().find(|line| line_text(line) == "  ~/proj/x 1").unwrap();
        assert_eq!(heading.spans.last().unwrap().style.fg, Some(Theme::for_name("dark").dim));
    }

    #[test]
    fn the_header_names_the_launcher_folder_with_a_tilde() {
        let (Some(home), Ok(cwd)) = (layout::home(), std::env::current_dir()) else { return };
        let cwd = cwd.display().to_string();
        let Some(rest) = cwd.strip_prefix(&home).filter(|rest| rest.starts_with('/')) else { return };
        let lines = texts(&frame(&[], [0; 3], None, &[false; 3], false, None, "model", "", &cwd, 200, 30, true, None));
        assert!(lines.iter().any(|line| line.ends_with(&format!("New sessions: model · ~{rest}"))));
        assert!(!lines.iter().any(|line| line.contains(&cwd)));
    }

    #[test]
    fn the_footer_chip_colours_its_mode_and_dims_the_rest() {
        use crate::permissions::Mode;
        let theme = Theme::for_name("dark");
        for (mode, colour) in [(Mode::Auto, theme.warning), (Mode::AcceptEdits, theme.mode_accept), (Mode::Plan, theme.mode_plan),
            (Mode::BypassPermissions, theme.error), (Mode::DontAsk, theme.error)] {
            assert_eq!(Chip { mode: Some(mode), ..Chip::default() }.spans(Some(&theme))[0].style.fg, Some(colour));
        }
        assert!(Chip { mode: Some(Mode::Manual), ..Chip::default() }.spans(Some(&theme)).is_empty());
        let chip = Chip { mode: Some(Mode::Auto), agent: Some("rev".into()), model: Some("haiku".into()), effort: Some("high".into()) };
        let line = footer_line(chip.spans(Some(&theme)), 80, Some(&theme));
        assert_eq!(line_text(&line), "  ⏵⏵ auto mode · @rev · haiku · high");
        assert_eq!(line.spans[1].style, Style::default().fg(theme.warning));
        assert_eq!(line.spans[2].style, theme.dim_style());
        let flags: Vec<String> = ["--permission-mode", "acceptEdits", "--agent", "rev"].map(String::from).to_vec();
        let launched = launch_chip(&flags, &defaults::Launch { model: Some("haiku".into()), effort: None });
        if MODE_CHIP.get().is_none() {
            assert_eq!(launched.mode, Some(Mode::AcceptEdits));
        }
        assert_eq!((launched.agent.as_deref(), launched.model.as_deref()), (Some("rev"), Some("haiku")));
    }

    #[test]
    fn a_busy_sidecar_shows_resume_after_host_loss() {
        let mut row = view_row("a", "working");
        row.record.state = "failed".into();
        row.record.unhosted_session = true;
        let rows = [row];
        assert!(hints("", Some(Selection::Row(0)), &rows, &[false; 3], None, 80).contains("enter to resume"));
    }

    #[test]
    fn footer_verbs_follow_the_row_draft_and_shell_mode() {
        let failed = view_row("a", "failed");
        let done = view_row("b", "done");
        let mut ask = view_row("c", "blocked");
        ask.record.tempo = "blocked".into();
        ask.record.state = "working".into();
        ask.needs = Some("approve Bash(ls)".into());
        let rows = [failed, done, ask];
        assert!(hints("", Some(Selection::Row(0)), &rows, &[false; 3], None, 80).contains("enter to resume"));
        assert!(hints("", Some(Selection::Row(1)), &rows, &[false; 3], None, 80).contains("enter to open"));
        assert!(hints("", Some(Selection::Row(2)), &rows, &[false; 3], None, 80).contains("space to see more"));
        assert_eq!(hints("", Some(Selection::Fold(2)), &rows, &[false; 3], None, 80), "enter to show all · ? for shortcuts");
        let text = |draft: &str, bash: Option<Color>| hint_actions(&Chrome { draft, ..Chrome::default() }, Some(Selection::Row(1)), &rows, &[false; 3], None, 100, bash)
            .iter().map(|span| span.content.to_string()).collect::<Vec<_>>();
        let composing = text("fix it", None);
        assert_eq!(&composing[..2], ["enter to create", "esc twice to clear"]);
        let find = crate::keybindings::agents_shortcut("agents:find");
        if !find.is_empty() {
            assert_eq!(composing[2], format!("{find} to find"));
        }
        assert_eq!(text("ls", Some(Color::Magenta)), ["! for shell mode"]);
    }

    #[test]
    fn esc_returns_to_the_origin_and_a_second_esc_clears_the_draft() {
        let rows = [view_row("orig", "blocked")];
        assert_eq!(escape_to(Some("orig".into()), &rows, |_| true), EscapeTo::Origin("orig".into()));
        assert_eq!(escape_to(Some("late".into()), &rows, |_| false), EscapeTo::Starting);
        assert_eq!(escape_to(Some("late".into()), &rows, |_| true), EscapeTo::Exit);
        assert_eq!(escape_to(None, &rows, |_| true), EscapeTo::Exit);
        let mut editor = Editor::default();
        editor.insert("fix the build");
        let mut ring = None;
        assert_eq!(escape_draft(&mut editor, &mut ring, ""), ESC_AGAIN);
        assert_eq!(editor.text, "fix the build");
        assert_eq!(escape_draft(&mut editor, &mut ring, ESC_AGAIN), CLEARED);
        assert!(editor.text.is_empty());
        assert_eq!(ring.as_deref(), Some("fix the build"));
        assert_eq!(hint_lifetime(ESC_AGAIN), Some(Duration::from_millis(800)));
        assert_eq!(hint_lifetime(CLEARED), Some(Duration::from_secs(5)));
        assert_eq!(hint_lifetime("Signing out…"), None);
    }

    #[test]
    fn the_finished_section_folds_into_a_selectable_more_row() {
        let mut rows = vec![view_row("w1", "working"), view_row("w2", "working")];
        for index in 0..12 {
            let mut row = view_row(&format!("d{index}"), "done");
            row.state_order = 10_000_000.0 - index as f64 * 120_000.0;
            rows.push(row);
        }
        let mut groups = Groups::new(&rows, false, &[]);
        groups.fold_finished(&rows, 24, &[false; 3], None);
        assert_eq!(groups.fold, Some((2, 7)));
        let items = selectable_grouped(&groups, &[false; 3]);
        assert_eq!(items.last(), Some(&Selection::Fold(2)));
        assert_eq!(items.iter().filter(|item| matches!(item, Selection::Row(_))).count(), 9);
        let mut opened = Groups::new(&rows, false, &[]);
        opened.fold_finished(&rows, 24, &[false; 3], Some("d10"));
        assert_eq!(opened.fold, None, "the opening row is never folded away");
        let mut targets = ListWindow::default();
        let lines = frame_full(&rows, [0, 2, 12], Some(Selection::Fold(2)), &[false; 3], None, "model", "", 80, 40, true, None,
            &groups, false, None, &Chrome::default(), &mut targets);
        let at = lines.iter().position(|line| line_text(line) == "❯ … 5 more").unwrap();
        assert_eq!(targets.item_at(at), Some(Selection::Fold(2)));
        assert!(texts(&lines).last().unwrap().contains("enter to show all"));
    }

    #[test]
    fn shell_mode_colours_the_composer_and_says_so() {
        let theme = Theme::for_name("dark");
        let rows = [view_row("a", "blocked")];
        let groups = Groups::new(&rows, false, &[]);
        let chrome = Chrome { bash: true, ..Chrome::default() };
        let lines = frame_full(&rows, [1, 0, 0], None, &[false; 3], None, "model", "", 60, 30, false, Some(&theme),
            &groups, false, None, &chrome, &mut ListWindow::default());
        let len = lines.len();
        assert_eq!(lines[len - 4].spans[0].style.fg, Some(theme.mode));
        assert_eq!(lines[len - 3].spans[0].content, "!");
        assert_eq!(lines[len - 3].spans[0].style.fg, Some(theme.mode));
        assert!(!lines[len - 3].spans.iter().any(|span| span.style.add_modifier.contains(Modifier::REVERSED)));
        let footer = &lines[len - 1];
        assert!(footer.spans.iter().any(|span| span.content == "! for shell mode" && span.style.fg == Some(theme.mode)));
    }

    #[test]
    fn pointer_entry_preserves_keyboard_focus_until_it_crosses_a_row() {
        let mut pointer = ListPointer::default();
        let first = Some(Selection::Row(0));
        let second = Some(Selection::Row(1));
        assert_eq!(pointer.enter((3, 6), first, first), None);
        assert_eq!(pointer.highlight, None);
        assert_eq!(pointer.enter((3, 7), second, first), second);
        assert_eq!(pointer.enter((3, 9), None, second), None);
        assert_eq!(pointer.highlight, second);
        assert_eq!(pointer.enter((3, 7), second, second), None);
        pointer.highlight = None;
        assert_eq!(pointer.enter((4, 7), second, first), None);
        assert_eq!(pointer.enter((4, 7), Some(Selection::Row(4)), first), None);
        assert_eq!(pointer.enter((5, 7), Some(Selection::Row(4)), first), Some(Selection::Row(4)));
    }

    #[test]
    fn scrolling_identical_rows_keeps_the_visible_job_as_the_click_target() {
        let rows: Vec<_> = (0..28).map(|i| {
            let mut row = view_row(&format!("task{i}"), "blocked");
            row.name = "same".into();
            row
        }).collect();
        let groups = Groups::new(&rows, false, &[]);
        let mut window = ListWindow::default();
        let render = |window: &mut ListWindow, index| frame_full(&rows, [28, 0, 0], Some(Selection::Row(index)),
            &[false; 3], None, "model", "", 100, 20, false, None, &groups, false, None, &Chrome::default(), window);
        let initial = render(&mut window, 0);
        assert_eq!(line_text(&initial[1]), "28 awaiting input");
        assert_eq!(window.item_at(4), Some(Selection::Row(0)));
        window.scroll = 6;
        let scrolled = render(&mut window, 0);
        assert_eq!(line_text(&scrolled[1]), line_text(&initial[5]));
        assert_eq!(window.item_at(0), None);
        assert_eq!(window.item_at(1), Some(Selection::Row(3)));
        assert_eq!(window.item_at(14), Some(Selection::Row(16)));
        assert_eq!(window.item_at(15), None);
        let last = render(&mut window, 27);
        assert!(line_text(&last[14]).starts_with('❯'));
        assert_eq!(window.item_at(14), Some(Selection::Row(27)));
        assert_eq!(line_text(&last[17]), line_text(&initial[17]));
    }

    #[test]
    fn scrolling_an_empty_view_keeps_the_visible_heading_but_clips_a_lone_hint() {
        let groups = Groups::new(&[], false, &[]);
        let mut window = ListWindow::default();
        let draw = |window: &mut ListWindow| frame_full(&[], [0; 3], None, &[false; 3], None, "model", "",
            80, 14, false, None, &groups, false, None, &Chrome::default(), window);
        window.scroll = 3;
        let first = draw(&mut window);
        assert_eq!(line_text(&first[0]), NEEDS);
        assert_eq!(line_text(&first[1]), NEEDS_HINT);
        window.scroll = 1;
        let clipped = draw(&mut window);
        assert!(line_text(&clipped[0]).is_empty());
        assert_eq!(line_text(&clipped[2]), NEEDS);
    }

    #[test]
    fn suggestions_shrink_the_roster_without_scrolling_away_the_first_job() {
        let rows: Vec<_> = (0..28).map(|i| view_row(&format!("job{i}"), "blocked")).collect();
        let groups = Groups::new(&rows, false, &[]);
        let chrome = Chrome { draft: "/", extra_rows: 16, ..Chrome::default() };
        let mut window = ListWindow::default();
        let draw = |window: &mut ListWindow| frame_full(&rows, [28, 0, 0], Some(Selection::Row(0)),
            &[false; 3], None, "model", "", 100, 30, false, None, &groups, false, None, &chrome, window);
        let first = draw(&mut window);
        assert_eq!(line_text(&first[1]), "28 awaiting input");
        assert_eq!(window.item_at(4), Some(Selection::Row(0)));
        assert_eq!(window.item_at(9), None);
        window.scroll = 3;
        let scrolled = draw(&mut window);
        assert_eq!(line_text(&scrolled[1]), line_text(&first[4]));
        assert_eq!(window.item_at(1), Some(Selection::Row(0)));
        assert_eq!(window.item_at(8), Some(Selection::Row(7)));
        assert_eq!(window.item_at(9), None);
    }

    #[test]
    fn hovering_tints_the_focused_row_across_the_screen() {
        let theme = Theme::for_name("dark");
        let rows = [view_row("a", "blocked")];
        let groups = Groups::new(&rows, false, &[]);
        let chrome = Chrome { hover: Some(Selection::Row(0)), ..Chrome::default() };
        let mut targets = ListWindow::default();
        let lines = frame_full(&rows, [1, 0, 0], Some(Selection::Row(0)), &[false; 3], None, "model", "", 60, 30, false, Some(&theme),
            &groups, false, None, &chrome, &mut targets);
        let at = lines.iter().position(|line| line_text(line).starts_with("❯ ✻ a")).unwrap();
        assert!(lines[at].spans.iter().all(|span| span.style.bg == Some(theme.user_bg)));
        assert_eq!(lines[at].spans.iter().map(|span| span.content.as_ref().width()).sum::<usize>(), 60);
        assert_eq!(targets.item_at(at), Some(Selection::Row(0)));
        let plain = frame_full(&rows, [1, 0, 0], Some(Selection::Row(0)), &[false; 3], None, "model", "", 60, 30, false, Some(&theme),
            &groups, false, None, &Chrome::default(), &mut ListWindow::default());
        let row = plain.iter().find(|line| line_text(line).starts_with("❯ ✻ a")).unwrap();
        assert!(row.spans.iter().all(|span| span.style.bg.is_none()));
    }

    #[test]
    fn a_filter_that_matches_nothing_says_what_it_looked_for() {
        let rows = [view_row("a", "blocked")];
        let mut groups = Groups::new(&rows, false, &[]);
        groups.filter(&rows, "zzz");
        let chrome = Chrome { query: Some("zzz"), ..Chrome::default() };
        let lines = frame_full(&rows, [1, 0, 0], None, &[false; 3], None, "model", "", 60, 30, true, None, &groups, false, None, &chrome, &mut ListWindow::default());
        assert!(texts(&lines).iter().any(|line| line == "  No sessions match \"zzz\""));
    }

    #[test]
    fn row_detail_follows_focus_the_origin_and_the_transcript_tail() {
        let mut row = view_row("a", "blocked");
        row.record.tempo = "blocked".into();
        row.needs = Some(crate::bg::NEEDS_PROMPT.into());
        row.detail = crate::bg::NEEDS_PROMPT.into();
        row.cwd = "/work/proj".into();
        assert_eq!(row_detail(&row, true, false), "space to send it a prompt");
        assert_eq!(row_detail(&row, true, true), "proj");
        assert_eq!(row_detail(&row, false, true), crate::bg::NEEDS_PROMPT);
        let mut active = view_row("b", "working");
        active.record.tempo = "active".into();
        active.detail = String::new();
        active.tail = Some("> fix the bug".into());
        assert_eq!(row_detail(&active, false, false), "> fix the bug");
        active.detail = "editing src/main.rs".into();
        assert_eq!(row_detail(&active, false, false), "editing src/main.rs");
    }

    #[test]
    fn the_peek_shows_questions_pull_requests_approval_asks_and_shell_replies() {
        let mut row = view_row("a", "blocked");
        row.needs = Some("Pick one".into());
        let asked = peek::Peek {
            questions: vec![peek::Question { text: "Which?".into(), options: vec![("A".into(), Some("first".into())), ("B".into(), None)] }],
            ..peek::Peek::default()
        };
        let children = [crate::fleet_pr::ChildPr {
            number: Some(4), label: "Fix it".into(), draft: false, diff: Some((3, 1)),
            chips: vec![("approved".into(), Some(crate::fleet_pr::ChipColor::Success))], tone: Some(crate::fleet_pr::Tone::Success),
        }];
        let view = PeekView { peek: Some(&asked), children: &children, bash: false };
        let text = texts(&reply_box(&row, &Editor::default(), 60, 30, None, "", false, &view));
        assert!(text.iter().any(|line| line.contains("│ Which?")));
        assert!(text.iter().any(|line| line.contains("  1. A · first")));
        assert!(text.iter().any(|line| line.contains("  2. B")));
        assert!(text.iter().any(|line| line.contains("press 1-2 or type your answer")));
        assert!(text.iter().any(|line| line.contains("#4 Fix it") && line.contains("+3 -1 approved")));
        let approval = peek::Peek { approval: true, ..peek::Peek::default() };
        let view = PeekView { peek: Some(&approval), ..PeekView::default() };
        assert!(texts(&reply_box(&row, &Editor::default(), 60, 30, None, "", false, &view)).iter().any(|line| line.contains("enter to open and answer")));
        let typed = Editor { text: "yes".into(), cursor: 3 };
        let text = texts(&reply_box(&row, &typed, 60, 30, None, "", false, &view));
        assert!(text.iter().any(|line| line.contains("esc then enter to open and answer")));
        assert!(!text.last().unwrap().contains("enter to send"));
        let shell = PeekView { bash: true, ..PeekView::default() };
        let text = texts(&reply_box(&row, &Editor::default(), 60, 30, None, "", false, &shell));
        assert!(text.iter().any(|line| line.starts_with("│ ! ")));
        assert_eq!(text.last().unwrap(), "  ! for shell mode · esc to close · ctrl+x to remove");
        let failed = view_row("b", "failed");
        assert!(texts(&reply_box(&failed, &Editor::default(), 60, 30, None, "", false, &PeekView::default())).last().unwrap().contains("enter to resume"));
    }
}
