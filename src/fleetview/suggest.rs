use std::path::Path;

use bun_width::StringWidth;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::commands::{CommandGroup, SlashCommand};
use crate::tui::markdown::Theme;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Background,
    Repo,
    Model,
    Command,
    Skill,
    Workflow,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Kind::Background => "background",
            Kind::Repo => "repo",
            Kind::Model => "model",
            Kind::Command => "command",
            Kind::Skill => "skill",
            Kind::Workflow => "workflow",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Suggestion {
    pub kind: Kind,
    pub name: String,
    pub description: String,
}

impl Suggestion {
    fn mention(&self) -> bool {
        matches!(self.kind, Kind::Background | Kind::Repo)
    }
}

pub(super) fn targets(cwd: &Path, rows: &[super::ViewRow]) -> Vec<Suggestion> {
    let mut items: Vec<_> = crate::agents::discover(cwd).into_iter()
        .filter(|agent| agent.source != crate::agents::AgentSource::BuiltIn)
        .map(|agent| Suggestion {
            kind: Kind::Background, name: agent.agent_type, description: first_line(&agent.when_to_use),
        }).collect();
    let mut seen: std::collections::HashSet<_> = items.iter().map(|item| item.name.clone()).collect();
    let mut add = |path: &Path| {
        let Some(name) = path.file_name().and_then(|part| part.to_str()) else { return };
        if name.chars().any(char::is_whitespace) || !seen.insert(name.to_owned()) { return; }
        items.push(Suggestion { kind: Kind::Repo, name: name.into(), description: path.display().to_string() });
    };
    for entry in std::fs::read_dir(cwd).into_iter().flatten().flatten() {
        if !entry.file_name().to_string_lossy().starts_with('.')
            && entry.file_type().is_ok_and(|kind| kind.is_dir() || kind.is_symlink())
            && std::fs::symlink_metadata(entry.path().join(".git")).is_ok()
        {
            add(&entry.path());
        }
    }
    for row in rows {
        add(Path::new(&row.cwd));
    }
    items.sort_by(|a, b| (a.kind == Kind::Repo).cmp(&(b.kind == Kind::Repo))
        .then_with(|| crate::agent_import::locale_compare(&a.name, &b.name)));
    items
}

#[derive(Default)]
pub(super) struct Mentions<'a> {
    pub cwd: Option<&'a str>,
    pub agent: Option<&'a str>,
    pub ranges: Vec<std::ops::Range<usize>>,
    pub repo_only: bool,
    first_repo_end: Option<usize>,
}

impl<'a> Mentions<'a> {
    pub fn parse(text: &str, targets: &'a [Suggestion]) -> Self {
        let mut found = Self::default();
        if !text.contains('@') { return found; }
        let mut task = false;
        for word in text.split_whitespace() {
            let item = word.strip_prefix('@').and_then(|name| {
                targets.iter().find(|item| item.name.eq_ignore_ascii_case(name))
            });
            let Some(item) = item else { task = true; continue };
            let start = word.as_ptr() as usize - text.as_ptr() as usize;
            if item.kind == Kind::Repo {
                found.cwd.get_or_insert(&item.description);
                found.first_repo_end.get_or_insert(start + word.len());
            } else {
                found.agent.get_or_insert(&item.name);
            }
            found.ranges.push(start..start + word.len());
        }
        found.repo_only = !task && found.cwd.is_some() && found.agent.is_none();
        found
    }

    pub fn prompt<'s>(&self, text: &'s str) -> std::borrow::Cow<'s, str> {
        if self.ranges.is_empty() { return text.into(); }
        let mut result = String::with_capacity(text.len());
        let mut offset = 0;
        for span in &self.ranges {
            result.push_str(&text[offset..span.start]);
            offset = span.end + usize::from(text[span.end..].starts_with(' '));
        }
        result.push_str(&text[offset..]);
        result.truncate(result.trim_end().len());
        result.drain(..result.len() - result.trim_start().len());
        result.into()
    }
}

fn view_description(name: &str) -> Option<&'static str> {
    match name {
        "diff" => Some(crate::tui::diff_wording(false, false)),
        "effort" => Some("Set effort for new sessions from this window (not saved)"),
        "fast" => Some("Turn fast mode on or off for new sessions from this window (not saved)"),
        "resume" => Some("Resume a past session"),
        _ => None,
    }
}

fn first_line(text: &str) -> String {
    text.split('\n').next().unwrap_or_default().to_string()
}

fn model_entry() -> Suggestion {
    Suggestion {
        kind: Kind::Model,
        name: "model".into(),
        description: "Set model for new sessions from this window (not saved)".into(),
    }
}

pub(super) fn catalog(cwd: &Path) -> Vec<Suggestion> {
    let default = crate::agent::default_model();
    let model = crate::prompt::model_display_name(default.trim_end_matches("[1m]"));
    let settings = crate::config::skills_settings(cwd);
    let bundled_disabled = crate::skills::bundled_disabled(&settings);
    let off = |name: &str| settings.get("skillOverrides").and_then(|overrides| overrides.get(name)).and_then(|value| value.as_str()) == Some("off");
    let builtin = |command: &SlashCommand| {
        let name = command.name.trim_start_matches('/');
        let kind = match (command.group, command.tag) {
            (CommandGroup::Builtin, _) => Kind::Command,
            (CommandGroup::Skill, Some("[dynamic workflow]")) => Kind::Workflow,
            (CommandGroup::Skill, _) => Kind::Skill,
        };
        let description = match view_description(name).filter(|_| kind == Kind::Command) {
            Some(text) => text.to_string(),
            None => first_line(&crate::commands::slash_description(command, &model)),
        };
        let name = if name == "changelog" { "release-notes" } else { name };
        Suggestion { kind, name: name.to_string(), description }
    };
    let listed = |command: &&SlashCommand| {
        let name = command.name.trim_start_matches('/');
        match command.group {
            CommandGroup::Skill => crate::commands::listed_skill(name)
                && crate::skills::bundled_available(name)
                && !(bundled_disabled && crate::commands::DISABLE_BUNDLED_HIDES.contains(&name))
                && !off(name),
            CommandGroup::Builtin => match command.name {
                "/fast" => crate::fast_mode::available(),
                "/login" => crate::commands::login_command_enabled(),
                "/doctor" => crate::commands::doctor_command_enabled(),
                _ => true,
            },
        }
    };
    // The launcher has no running session to supply bundled workflows or promo commands.
    let mut rows: Vec<Suggestion> = crate::commands::SLASH_COMMANDS.iter()
        .filter(|command| command.tag != Some("[dynamic workflow]"))
        .filter(listed)
        .chain(crate::commands::open_gated_commands().filter(|command| !matches!(command.name, "/stickers" | "/radio")))
        .map(builtin)
        .collect();
    for command in crate::commands::dispatchable_commands(cwd) {
        let name = command.name.trim_start_matches('/');
        if off(name) {
            continue;
        }
        rows.push(Suggestion {
            kind: if command.workflow { Kind::Workflow } else { Kind::Skill },
            name: name.to_string(),
            description: first_line(&command.description),
        });
    }
    for skill in crate::commands::load_custom_skills(cwd) {
        if off(&skill.name) || rows.iter().any(|row| row.kind != Kind::Command && row.name == skill.name) {
            continue;
        }
        rows.push(Suggestion { kind: Kind::Skill, description: first_line(&skill.description), name: skill.name });
    }
    rows
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ask {
    ModelArg,
    Slash,
    Mention,
    Word,
}

pub(super) fn matches(query: &str, catalog: &[Suggestion], models: &[(String, Option<String>)], targets: &[Suggestion], mentions: &Mentions<'_>) -> (Option<Ask>, Vec<Suggestion>) {
    let first_word = query.split(' ').next().unwrap_or_default().to_lowercase();
    let starts_slash = first_word.starts_with('/');
    let ordered = |mut rows: Vec<Suggestion>, prefix: &str| {
        rows.sort_by(|a, b| {
            let (a_prefix, b_prefix) = (a.name.to_lowercase().starts_with(prefix), b.name.to_lowercase().starts_with(prefix));
            b_prefix.cmp(&a_prefix).then_with(|| crate::agent_import::locale_compare(&a.name, &b.name))
        });
        rows
    };
    let trimmed = query.trim_start();
    if trimmed.get(..6).is_some_and(|head| head.eq_ignore_ascii_case("/model")) {
        let rest = &trimmed[6..];
        if rest.starts_with(char::is_whitespace) && !rest.trim_start().contains(char::is_whitespace) {
            let wanted = rest.trim_start().to_lowercase();
            let rows = models.iter()
                .filter(|(value, _)| value.to_lowercase().starts_with(&wanted))
                .map(|(value, description)| Suggestion {
                    kind: Kind::Model,
                    name: value.clone(),
                    description: first_line(description.as_deref().unwrap_or_default()),
                })
                .collect();
            return (Some(Ask::ModelArg), rows);
        }
    }
    let last = query.rsplit(char::is_whitespace).next().unwrap_or_default();
    if let Some(word) = last.strip_prefix('@') {
        let word = word.to_lowercase();
        let has_repo = mentions.first_repo_end.is_some_and(|end| end < query.len());
        let rows = targets.iter().filter(|row| (!has_repo || row.kind != Kind::Repo)
            && row.name.to_lowercase().starts_with(&word)).cloned().collect();
        return (Some(Ask::Mention), rows);
    }
    if let Some(word) = last.strip_prefix('/') {
        let word = word.to_lowercase();
        let rows = starts_slash.then(model_entry).into_iter()
            .chain(catalog.iter().cloned())
            .filter(|row| row.name.to_lowercase().contains(&word))
            .collect();
        return (Some(Ask::Slash), ordered(rows, &word));
    }
    if first_word.is_empty() || starts_slash || query.contains(' ') {
        return (None, Vec::new());
    }
    let mut rows: Vec<Suggestion> = targets.iter().chain(catalog)
        .filter(|row| row.name.to_lowercase().starts_with(&first_word)).cloned().collect();
    let commands = rows.partition_point(Suggestion::mention);
    rows[commands..].sort_by(|a, b| crate::agent_import::locale_compare(&a.name, &b.name));
    (Some(Ask::Word), rows)
}

pub(super) fn apply(query: &str, ask: Ask, picked: &Suggestion) -> String {
    match ask {
        Ask::Mention | Ask::Word if picked.mention() => {
            let last = query.rsplit(char::is_whitespace).next().unwrap_or_default();
            format!("{}@{} ", &query[..query.len() - last.len()], picked.name)
        }
        Ask::ModelArg => format!("/model {}", picked.name),
        Ask::Slash => {
            let last = query.rsplit(char::is_whitespace).next().unwrap_or_default();
            format!("{}/{} ", &query[..query.len() - last.len()], picked.name)
        }
        Ask::Word | Ask::Mention => format!("/{} ", picked.name),
    }
}

fn room(rows: usize) -> usize {
    (rows / 2).max(6).min(rows.saturating_sub(3)).max(1)
}

fn name_lane(columns: usize) -> usize {
    let cap = columns * 2 / 5;
    if 35 <= cap {
        return 35;
    }
    let spare = columns as isize - cap as isize - 4 - 1;
    cap + if spare < 0 { 2 } else { spare.min(2) as usize }
}

fn wrap_first(text: &str, width: usize) -> (String, String) {
    if width == 0 || text.width() <= width {
        return (text.to_string(), String::new());
    }
    let mut cut = 0;
    let mut used = 0;
    for grapheme in bun_width::graphemes::graphemes(text) {
        let columns = bun_width::width(grapheme);
        if used + columns > width { break; }
        used += columns;
        cut += grapheme.len();
    }
    let (head, rest) = text.split_at(cut);
    if let Some(rest) = rest.strip_prefix(' ') {
        return (head.to_string(), rest.trim_start().to_string());
    }
    match head.rfind(' ') {
        Some(space) if space > 0 => (head[..space].to_string(), text[space + 1..].to_string()),
        _ => (head.to_string(), rest.to_string()),
    }
}

fn keep_tail(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_string();
    }
    if width <= 1 {
        return "\u{2026}".to_string();
    }
    let graphemes: Vec<&str> = bun_width::graphemes::graphemes(text).collect();
    let mut used = 0;
    let mut start = graphemes.len();
    for (index, grapheme) in graphemes.iter().enumerate().rev() {
        let columns = bun_width::width(grapheme);
        if used + columns > width - 1 { break; }
        used += columns;
        start = index;
    }
    format!("\u{2026}{}", graphemes[start..].concat())
}

fn wrapped_height(description: &str, columns: usize) -> usize {
    let width = columns.saturating_sub(name_lane(columns) + 4);
    if width == 0 || description.is_empty() {
        return 1;
    }
    if description.replace(['\n', '\r'], " ").trim().width() > width { 2 } else { 1 }
}

#[derive(Default)]
pub(super) struct Pointer {
    over: Option<(Kind, String)>,
    active: bool,
}

impl Pointer {
    pub fn enter(&mut self, item: Option<&Suggestion>) {
        if let Some(item) = item {
            if !self.over.as_ref().is_some_and(|(kind, name)| *kind == item.kind && *name == item.name) {
                self.over = Some((item.kind, item.name.clone()));
                self.active = true;
            }
        } else {
            *self = Self::default();
        }
    }

    pub fn navigate(&mut self) {
        self.active = false;
    }

    pub fn hovered(&self, items: &[Suggestion]) -> Option<usize> {
        let (kind, name) = self.over.as_ref().filter(|_| self.active)?;
        items.iter().position(|item| item.kind == *kind && item.name == *name)
    }
}

#[derive(Default)]
pub(super) struct Menu {
    pub lines: Vec<Line<'static>>,
    targets: Vec<usize>,
}

impl Menu {
    pub fn item_at(&self, row: usize, column: usize, columns: usize) -> Option<usize> {
        if column < 2 || column >= columns.saturating_sub(2) {
            return None;
        }
        self.targets.get(row).copied()
    }
}

pub(super) fn menu(items: &[Suggestion], selected: usize, hover: Option<usize>, show_slash: bool, columns: usize, rows: usize, theme: Option<&Theme>) -> Menu {
    let count = items.len();
    if count == 0 {
        return Menu::default();
    }
    let space = room(rows);
    let overflow = space >= 3 && count > space;
    let window = if overflow { space - 1 } else { space };
    let focus = selected.min(count - 1);
    let first = focus.saturating_sub(window);
    let slice = &items[first..(focus + window + 1).min(count)];
    let may_wrap = window >= 2;
    let at = focus - first;
    let described = |item: &Suggestion| format!("{} \u{b7} {}", item.kind.label(), item.description);
    let natural: Vec<usize> = slice.iter().enumerate()
        .map(|(index, item)| if may_wrap && (!overflow || index == at) { wrapped_height(&described(item), columns) } else { 1 })
        .collect();
    let all_wrap = !overflow && natural.iter().sum::<usize>() <= window;
    let focus_wraps = overflow || count < window;
    let heights: Vec<usize> = natural.iter().enumerate()
        .map(|(index, height)| if all_wrap || (focus_wraps && index == at) { *height } else { 1 })
        .collect();
    let (mut start, mut end) = (at, at + 1);
    let mut used = heights[at];
    let mut above = 0;
    let half = window / 2;
    while start > 0 && used < window && above + heights[start - 1] <= half {
        start -= 1;
        above += heights[start];
    }
    used += above;
    while end < slice.len() && used + heights[end] <= window {
        used += heights[end];
        end += 1;
    }
    while start > 0 && used + heights[start - 1] <= window {
        start -= 1;
        used += heights[start];
    }
    let dim = theme.map_or_else(|| Style::default().add_modifier(Modifier::DIM), Theme::dim_style);
    let accent = theme.map_or_else(Style::default, |theme| Style::default().fg(theme.suggestion));
    let lane = name_lane(columns);
    let description_width = columns.saturating_sub(lane + 4);
    let mut targets = Vec::with_capacity(used);
    let mut out = Vec::with_capacity(space);
    for (index, item) in slice.iter().enumerate().take(end).skip(start) {
        // Hover changes the active item, never the wrapping or the keyboard window.
        let chosen = first + index == hover.unwrap_or(focus);
        let style = if chosen { accent } else { dim };
        let display = if item.mention() { format!("@{}", item.name) }
            else if show_slash { format!("/{}", item.name) } else { item.name.clone() };
        let name = keep_tail(&display, lane.saturating_sub(4));
        let pad = " ".repeat(lane.saturating_sub(name.width() + 2));
        let text = described(item).replace(['\n', '\r'], " ").trim().to_string();
        let wraps = may_wrap && (all_wrap || (focus_wraps && index == at));
        let (head, rest) = if wraps { wrap_first(&text, description_width) } else { (super::truncate(&text, description_width), String::new()) };
        out.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(if chosen { "\u{276f} " } else { "  " }, style),
            Span::styled(name, style),
            Span::raw(pad),
            Span::styled(head, style),
        ]));
        targets.push(first + index);
        if !rest.is_empty() {
            targets.push(first + index);
            out.push(Line::from(vec![
                Span::raw(" ".repeat(2 + lane)),
                Span::styled(super::truncate(&rest, columns.saturating_sub(lane + 4)), style),
            ]));
        }
    }
    if overflow {
        let mut spans = vec![Span::raw("  ")];
        let hidden_above = first + start;
        let hidden_below = count - first - end;
        if hidden_above > 0 {
            spans.push(Span::raw("  "));
            spans.push(Span::styled(format!("\u{2191} {hidden_above} more"), dim));
        }
        if hidden_below > 0 {
            spans.push(Span::raw("  "));
            spans.push(Span::styled(format!("\u{2193} {hidden_below} more"), dim));
        }
        out.push(Line::from(spans));
    }
    let held = if all_wrap { 0 } else { window.min(count + 1) };
    out.extend(std::iter::repeat_n(Line::raw(""), held.saturating_sub(used)));
    Menu { lines: out, targets }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(kind: Kind, name: &str) -> Suggestion {
        Suggestion { kind, name: name.into(), description: String::new() }
    }

    #[test]
    fn slash_lists_names_holding_the_word_prefix_matches_first() {
        let catalog = [row(Kind::Command, "context"), row(Kind::Skill, "fix-tests"), row(Kind::Command, "clear"),
            row(Kind::Command, "fast"), row(Kind::Command, "tasks")];
        let (ask, rows) = matches("/t", &catalog, &[], &[], &Mentions::default());
        assert_eq!(ask, Some(Ask::Slash));
        let names: Vec<&str> = rows.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(names, ["tasks", "context", "fast", "fix-tests"]);
        let (_, rows) = matches("/mo", &[row(Kind::Command, "model")], &[], &[], &Mentions::default());
        assert_eq!(rows.iter().map(|row| row.kind).collect::<Vec<_>>(), [Kind::Model, Kind::Command]);
        let (_, rows) = matches("run /mo", &[row(Kind::Command, "model")], &[], &[], &Mentions::default());
        assert_eq!(rows.iter().map(|row| row.kind).collect::<Vec<_>>(), [Kind::Command]);
        assert_eq!(apply("run /mo", Ask::Slash, &rows[0]), "run /model ");
    }

    #[test]
    fn a_lone_word_lists_what_it_begins_and_model_args_list_models() {
        let catalog = [row(Kind::Command, "config"), row(Kind::Command, "compact"), row(Kind::Command, "clear")];
        let (ask, rows) = matches("co", &catalog, &[], &[], &Mentions::default());
        assert_eq!(ask, Some(Ask::Word));
        assert_eq!(rows.iter().map(|row| row.name.as_str()).collect::<Vec<_>>(), ["compact", "config"]);
        assert_eq!(apply("co", Ask::Word, &rows[0]), "/compact ");
        assert_eq!(matches("co the tests", &catalog, &[], &[], &Mentions::default()).1, Vec::new());
        let models = [("haiku".to_string(), None), ("sonnet".to_string(), Some("Sonnet\nmore".to_string()))];
        let (ask, rows) = matches("/model s", &catalog, &models, &[], &Mentions::default());
        assert_eq!(ask, Some(Ask::ModelArg));
        assert_eq!(rows, [Suggestion { kind: Kind::Model, name: "sonnet".into(), description: "Sonnet".into() }]);
        assert_eq!(apply("/model s", Ask::ModelArg, &rows[0]), "/model sonnet");
    }

    #[test]
    fn mentions_choose_first_targets_and_leave_unrecognized_words_in_the_task() {
        let targets = [
            row(Kind::Background, "Review"),
            Suggestion { kind: Kind::Repo, name: "app".into(), description: "/project/app".into() },
            Suggestion { kind: Kind::Repo, name: "api".into(), description: "/project/api".into() },
        ];
        let text = "Δ @APP fix @Review @api @unknown";
        let parsed = Mentions::parse(text, &targets);
        assert_eq!(parsed.cwd, Some("/project/app"));
        assert_eq!(parsed.agent, Some("Review"));
        assert_eq!(parsed.prompt(text), "Δ fix @unknown");
        assert!(Mentions::parse("@app ", &targets).repo_only);
        let text = "check @api @";
        let (ask, choices) = matches(text, &[], &[], &targets, &Mentions::parse(text, &targets));
        assert_eq!(choices, targets[..1]);
        assert_eq!(apply(text, ask.unwrap(), &choices[0]), "check @api @Review ");
    }

    #[test]
    fn hovering_a_wrapped_option_keeps_keyboard_focus_and_both_lines_clickable() {
        let mut model = row(Kind::Model, "model");
        model.description = "Set model for new sessions from this window (not saved)".into();
        let items = [row(Kind::Command, "mobile"), model, row(Kind::Command, "model")];
        let mut pointer = Pointer::default();
        pointer.enter(Some(&items[1]));
        let view = menu(&items, 0, pointer.hovered(&items), true, 100, 30, None);
        assert!(super::super::line_text(&view.lines[1]).contains("❯ /model"));
        assert_eq!(view.item_at(1, 2, 100), Some(1));
        assert_eq!(view.item_at(2, 97, 100), Some(1));
        assert_eq!(view.item_at(2, 98, 100), None);
        assert_eq!(view.item_at(3, 1, 100), None);
        assert_eq!(view.item_at(3, 2, 100), Some(2));
        pointer.navigate();
        pointer.enter(Some(&items[1]));
        assert_eq!(pointer.hovered(&items), None);
        pointer.enter(Some(&items[2]));
        assert_eq!(pointer.hovered(&items), Some(2));
        pointer.enter(None);
        assert_eq!(pointer.hovered(&items), None);
    }

    #[test]
    fn rows_put_the_description_after_a_35_column_lane_and_count_what_is_hidden() {
        let items: Vec<Suggestion> = (0..20).map(|index| Suggestion { kind: Kind::Command, name: format!("c{index:02}"), description: "d".into() }).collect();
        let view = menu(&items, 0, None, true, 100, 24, None);
        assert_eq!(view.item_at(11, 10, 100), None);
        let text: Vec<String> = view.lines.iter()
            .map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect())
            .collect();
        assert_eq!(text[0], format!("  \u{276f} /c00{}command \u{b7} d", " ".repeat(35 - 2 - 4)));
        assert_eq!(text.len(), 12);
        assert_eq!(text[11], "    \u{2193} 9 more");
    }
}
