use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;

use super::markdown::Theme;
use super::{option_list, InputState};
use crate::tools::{Runtime, TaskInfo};
use crate::workflow::{history, progress, save};

pub(super) fn display_text(text: &str) -> String {
    shown_text(text, false)
}

pub(super) fn display_text_keeping_lines(text: &str) -> String {
    shown_text(text, true)
}

fn shown_text(text: &str, keep_lines: bool) -> String {
    text.chars().filter_map(|ch| {
        if ch == '\n' {
            return Some(if keep_lines { '\n' } else { ' ' });
        }
        if ch == '\t' {
            return Some(' ');
        }
        if ch.is_control() || matches!(ch,
            '\u{00ad}' | '\u{034f}' | '\u{061c}' | '\u{180e}' |
            '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' |
            '\u{2060}'..='\u{206f}' | '\u{fe00}'..='\u{fe0f}' |
            '\u{feff}' | '\u{fff9}'..='\u{fffb}' |
            '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}' |
            '\u{e0000}'..='\u{e007f}' | '\u{e0100}'..='\u{e01ef}'
        ) {
            None
        } else {
            Some(ch)
        }
    }).collect()
}

struct Workflow {
    task_id: String,
    run_id: String,
    description: String,
    name: Option<String>,
    status: String,
    start_time: u64,
    duration_ms: u64,
    agent_count: usize,
    total_tokens: u64,
    progress: progress::Rows,
    script: Option<save::Source>,
}

impl Workflow {
    fn with_rows<R>(&self, rt: &Runtime, session: Option<&str>, read: impl FnOnce(&progress::Rows) -> R) -> R {
        match session.and_then(|id| crate::workflow::progress_for(rt, id, &self.run_id, &self.task_id)) {
            Some(progress) => progress.read(read),
            None => read(&self.progress),
        }
    }
}

#[derive(Default, PartialEq, Eq)]
enum View {
    #[default]
    List,
    Detail,
    DetailFromList,
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum Focus {
    #[default]
    Phases,
    Agents,
    Card,
}

#[derive(Default)]
struct Detail {
    focus: Focus,
    phase: usize,
    // `Rows::agents` uses call indexes, which survive filter changes.
    agent: Option<usize>,
    filter: Option<progress::State>,
    card_expanded: bool,
    card_scroll: usize,
}

impl Detail {
    fn phase_count(rows: &progress::Rows) -> usize {
        rows.phase_views().len()
    }

    fn agents(rows: &progress::Rows, phase: usize, filter: Option<progress::State>) -> Vec<(usize, &progress::Agent)> {
        let views = rows.phase_views();
        let Some(view) = views.get(phase) else { return Vec::new() };
        view.agents.iter()
            .filter_map(|id| rows.agents.get(id).map(|agent| (*id, agent)))
            .filter(|(_, agent)| filter.is_none_or(|state| state == agent.state))
            .collect()
    }

    fn selected_phase(&self, rows: &progress::Rows) -> usize {
        self.phase.min(Self::phase_count(rows).saturating_sub(1))
    }

    fn control_target(&self, rows: &progress::Rows) -> Option<(usize, String)> {
        let (index, agent) = match self.focus {
            Focus::Phases => return None,
            Focus::Card => {
                let index = self.agent?;
                (index, rows.agents.get(&index)?)
            }
            Focus::Agents => {
                let agents = Self::agents(rows, self.selected_phase(rows), self.filter);
                agents.iter().copied().find(|&(index, _)| Some(index) >= self.agent).or_else(|| agents.last().copied())?
            }
        };
        if !agent.controllable() { return None; }
        Some((index, agent.agent_id.clone()?))
    }

    fn back(&mut self) -> bool {
        self.focus = match self.focus {
            Focus::Card => Focus::Agents,
            Focus::Agents => Focus::Phases,
            Focus::Phases => return false,
        };
        if self.focus == Focus::Phases { self.filter = None; }
        true
    }

    fn handle(&mut self, key: KeyCode, rows: &progress::Rows) {
        let phase = self.selected_phase(rows);
        let agents = Self::agents(rows, phase, self.filter);
        let selected = agents.iter().find(|&&(id, _)| Some(id) >= self.agent).or_else(|| agents.last()).map(|&(id, _)| id);
        let up = matches!(key, KeyCode::Up | KeyCode::Char('k'));
        match key {
            KeyCode::Up | KeyCode::Down | KeyCode::Char('j' | 'k') => {
                match self.focus {
                    Focus::Phases => {
                        let count = Self::phase_count(rows);
                        self.phase = if up { phase.saturating_sub(1) } else { (phase + 1).min(count.saturating_sub(1)) };
                        self.agent = None;
                        self.filter = None;
                    }
                    Focus::Card if key == KeyCode::Char('j') => self.card_scroll = (self.card_scroll + 1).min(7),
                    Focus::Card if key == KeyCode::Char('k') => self.card_scroll = self.card_scroll.saturating_sub(1),
                    _ => {
                        let from = if self.focus == Focus::Card { self.agent } else { selected };
                        let adjacent = if up {
                            agents.iter().rfind(|&&(id, _)| Some(id) < from).copied()
                        } else {
                            agents.iter().find(|&&(id, _)| Some(id) > from).copied()
                        };
                        self.agent = adjacent.map(|(id, _)| id).or(from);
                        self.card_expanded = false;
                        self.card_scroll = 0;
                    }
                }
            }
            KeyCode::Enter | KeyCode::Right if selected.is_some() || self.focus == Focus::Card => match self.focus {
                Focus::Phases => {
                    self.focus = Focus::Agents;
                    self.agent = selected;
                    self.filter = None;
                }
                Focus::Agents => {
                    self.focus = Focus::Card;
                    self.agent = selected;
                    self.card_expanded = false;
                    self.card_scroll = 0;
                }
                Focus::Card if key == KeyCode::Enter => {
                    self.card_expanded = !self.card_expanded;
                    self.card_scroll = 0;
                }
                Focus::Card => {}
            },
            KeyCode::Char('f') if self.focus == Focus::Agents => {
                use progress::State::*;
                let filters = [Some(Queued), Some(Running), Some(Done), Some(Error), Some(Stopped), None];
                let start = filters.iter().position(|&filter| filter == self.filter).unwrap_or(filters.len() - 1);
                self.filter = filters.iter().cycle().skip(start + 1).take(filters.len()).copied()
                    .find(|&filter| filter.is_none() || !Self::agents(rows, phase, filter).is_empty()).flatten();
                self.agent = None;
            }
            _ => {}
        }
    }

    fn panes(&self, out: &mut Vec<Line<'static>>, rows: &progress::Rows, width: usize, room: usize, active: bool, theme: &Theme) -> (usize, bool, bool) {
        let views = rows.phase_views();
        let tight = room < 18;
        let phase = self.phase.min(views.len().saturating_sub(1));
        let on_phases = self.focus == Focus::Phases;
        let filter = (!on_phases).then_some(self.filter).flatten();
        let agents = Self::agents(rows, phase, filter);
        let clamped = agents.partition_point(|&(id, _)| Some(id) < self.agent).min(agents.len().saturating_sub(1));
        let dim = theme.dim_style();
        if self.focus == Focus::Card {
            let viewport = room.saturating_sub(if tight { 8 } else { 9 }).max(3);
            let (card, scrolls, expandable) = self.card(rows, &agents, clamped, viewport);
            for line in card {
                out.push(Line::from(format!("  {}", option_list::truncate(&line, width))));
            }
            return (out.len(), scrolls, expandable);
        }
        let Some(view) = views.get(phase) else {
            out.push(Line::from(vec![Span::raw("  "), Span::styled("No agents yet.", dim)]));
            return (out.len(), false, false);
        };
        let shown_count = |count: usize| match filter.map(filter_name) {
            Some(label) => format!("showing {count} {label}"),
            None => format!("{count} {}", if count == 1 { "agent" } else { "agents" }),
        };
        let empty = || if view.status == progress::PhaseStatus::NotStarted {
            "Not started yet".to_string()
        } else {
            filter.map(filter_name).map_or_else(|| "No agents".to_string(), |label| format!("No {label} agents"))
        };
        let room_left = width.saturating_sub(7);
        let widest = views.iter().enumerate().map(|(index, view)| {
            let count = phase_count_text(view);
            2 + width_of(&phase_glyph(view, index)) + 1 + width_of(&display_text(&view.title)) + if count.is_empty() { 0 } else { 1 + width_of(&count) }
        }).max().unwrap_or(0).max(14);
        let left = widest.min(34).min(room_left.saturating_sub(24)).max(12);
        let right = room_left.saturating_sub(left);
        if width >= 64 && right >= 20 {
            let viewport = room.saturating_sub(if tight { 7 } else { 8 }).max(1);
            let phases = window(phase, views.len(), viewport);
            let shown = window(clamped, agents.len(), viewport);
            let label = label_width(&agents, right.saturating_sub(4));
            let title = format!("{} \u{b7} {}", display_text(&view.title), shown_count(agents.len()));
            out.push(box_edge(true, left, right, Some("Phases"), Some(&title), None, None, theme));
            for row in 0..viewport {
                let at = phases.0 + row;
                let left_segs = if at < phases.1 { phase_cells(&views[at], at, phase, on_phases, left, theme) } else { Vec::new() };
                let call = shown.0 + row;
                let right_segs = if call < shown.1 {
                    let selected = self.focus == Focus::Agents && call == clamped;
                    let mut segs = vec![Span::styled(if selected { "\u{276f}" } else { " " }, colour("permission", theme))];
                    segs.extend(agent_cells(agents[call].1, selected, right, label, 4, active, theme));
                    segs
                } else if agents.is_empty() && row == 0 {
                    vec![Span::styled(empty(), dim)]
                } else {
                    Vec::new()
                };
                let mut line = vec![Span::raw("  "), Span::styled("\u{2502} ", colour("text", theme))];
                line.extend(fit(left_segs, left));
                line.push(Span::styled(" \u{2502} ", colour("text", theme)));
                line.extend(fit(right_segs, right));
                line.push(Span::styled(" \u{2502}", colour("text", theme)));
                out.push(Line::from(line));
            }
            let tag = |window: (usize, usize), total: usize| (total > viewport).then(|| window_tag(window, total));
            out.push(box_edge(false, left, right, None, None, tag(phases, views.len()).as_deref(), tag(shown, agents.len()).as_deref(), theme));
            return (out.len(), false, false);
        }
        // The stacked layout: the phases, then a box of the selected one's agents.
        let budget = room.saturating_sub(if tight { 8 } else { 11 });
        let listed = budget.saturating_sub(3).max(1);
        let overflow = views.len() > listed;
        let phase_rows = if overflow { listed.saturating_sub(1).max(1) } else { views.len() };
        let viewport = budget.saturating_sub(phase_rows + usize::from(overflow)).max(1);
        let phases = window(phase, views.len(), phase_rows);
        for at in phases.0..phases.1 {
            out.push(stacked_phase_row(&views[at], at, at == phase, theme));
        }
        if overflow {
            out.push(Line::from(Span::styled(format!("    {}", option_list::truncate(&window_tag(phases, views.len()), width.saturating_sub(2))), dim)));
        }
        let grow_at = out.len();
        let inner = width.saturating_sub(4).max(12);
        let rule = |text: String| Span::styled(text, colour("text", theme));
        out.push(Line::from(vec![Span::raw("  "), rule(format!("\u{256d}{}\u{256e}", "\u{2500}".repeat(inner + 2)))]));
        let boxed = |out: &mut Vec<Line<'static>>, segs: Vec<Span<'static>>| {
            let mut line = vec![Span::raw("  "), rule("\u{2502} ".into())];
            line.extend(fit(segs, inner));
            line.push(rule(" \u{2502}".into()));
            out.push(Line::from(line));
        };
        let title_style = colour("permission", theme).add_modifier(Modifier::BOLD);
        if tight {
            let count = option_list::truncate(&format!(" \u{b7} {}", shown_count(agents.len())), inner.saturating_sub(1).max(1));
            let title = option_list::truncate(&display_text(&view.title), inner.saturating_sub(width_of(&count)).max(1));
            boxed(out, vec![Span::styled(title, title_style), Span::styled(count, dim)]);
        } else {
            boxed(out, vec![Span::styled(option_list::truncate(&display_text(&view.title), inner), title_style)]);
            boxed(out, vec![Span::styled(option_list::truncate(&shown_count(agents.len()), inner), dim)]);
            boxed(out, Vec::new());
        }
        let shown = window(clamped, agents.len(), viewport);
        let mut body = 0;
        if agents.is_empty() {
            boxed(out, vec![Span::styled(empty(), dim)]);
            body += 1;
        } else {
            let label = label_width(&agents, inner.saturating_sub(5));
            for call in shown.0..shown.1 {
                let selected = self.focus == Focus::Agents && call == clamped;
                let mut segs = vec![Span::styled(if selected { "\u{276f}" } else { " " }, colour("permission", theme)), Span::raw(" ")];
                segs.extend(agent_cells(agents[call].1, selected, inner, label, 5, active, theme));
                boxed(out, segs);
                body += 1;
            }
        }
        for _ in body..viewport {
            boxed(out, Vec::new());
        }
        let tag = (agents.len() > viewport).then(|| format!(" {} ", window_tag(shown, agents.len()))).unwrap_or_default();
        out.push(Line::from(vec![
            Span::raw("  "),
            rule(format!("\u{2570}{}", "\u{2500}".repeat((inner + 2).saturating_sub(width_of(&tag))))),
            Span::styled(tag, dim),
            rule("\u{256f}".into()),
        ]));
        (grow_at, false, false)
    }

    fn card(&self, rows: &progress::Rows, agents: &[(usize, &progress::Agent)], clamped: usize, height: usize) -> (Vec<String>, bool, bool) {
        let Some(agent) = self.agent.and_then(|id| rows.agents.get(&id)).or_else(|| agents.get(clamped).map(|&(_, agent)| agent)) else { return (Vec::new(), false, false) };
        let (_, status) = agent_status(agent.state, agent.cached);
        let status = if agent.skipped { "skipped" } else { status };
        let outcome = match agent.state {
            progress::State::Queued => "Waiting for an agent slot.",
            progress::State::Running => "Still running…",
            progress::State::Done if agent.cached => "Reused a reviewed result.",
            progress::State::Done => "Completed.",
            progress::State::Error => "Agent failed.",
            progress::State::Stopped if agent.skipped => "Skipped.",
            progress::State::Stopped => "The workflow stopped before this agent finished.",
        };
        let attempt = if agent.attempt > 1 { format!(" · attempt {} (you retried)", agent.attempt) } else { String::new() };
        let mut lines = vec![format!("{} · {status}{attempt}", display_text(&agent.label)), "Activity".into(),
            format!("{} tool calls · {} tokens", agent.tool_calls, agent.tokens)];
        if self.card_expanded {
            if let Some(started) = agent.started_at {
                let queued = started.saturating_sub(agent.queued_at);
                let duration = agent.last_progress_at.saturating_sub(started);
                lines.push(format!("{queued} ms queued · {duration} ms active"));
            }
            if let Some(id) = &agent.agent_id {
                lines.push(format!("Agent {}", display_text(id)));
            }
        }
        lines.extend(["Outcome".into(), outcome.into()]);
        let flags = (lines.len() > height, agent.started_at.is_some() || agent.agent_id.is_some());
        let start = self.card_scroll.min(lines.len().saturating_sub(height));
        (lines.into_iter().skip(start).take(height).collect(), flags.0, flags.1)
    }
}

fn width_of(text: &str) -> usize {
    bun_width::width(text)
}

fn colour(name: &str, theme: &Theme) -> Style {
    super::mod_render::color(name, theme).map_or_else(Style::default, |colour| Style::default().fg(colour))
}

fn filter_name(state: progress::State) -> &'static str {
    match state {
        progress::State::Queued => "queued",
        progress::State::Running => "running",
        progress::State::Done => "completed",
        progress::State::Error => "failed",
        progress::State::Stopped => "stopped",
    }
}

fn window(at: usize, count: usize, size: usize) -> (usize, usize) {
    if count <= size {
        return (0, count);
    }
    let from = at.saturating_sub(size / 2).min(count - size);
    (from, from + size)
}

fn window_tag((from, to): (usize, usize), total: usize) -> String {
    format!("{} {}\u{2013}{to} of {total} {}", if from > 0 { "\u{2191}" } else { " " }, from + 1, if to < total { "\u{2193}" } else { " " })
}

fn fit(segs: Vec<Span<'static>>, width: usize) -> Vec<Span<'static>> {
    let mut used = 0;
    let mut out = Vec::with_capacity(segs.len() + 1);
    for seg in segs {
        let seg_width = width_of(&seg.content);
        if used + seg_width > width {
            let room = width - used;
            let cut = if room > 0 { option_list::truncate(&seg.content, room) } else { String::new() };
            used += width_of(&cut);
            if !cut.is_empty() {
                out.push(Span::styled(cut, seg.style));
            }
            break;
        }
        used += seg_width;
        out.push(seg);
    }
    out.push(Span::raw(" ".repeat(width.saturating_sub(used))));
    out
}

#[allow(clippy::too_many_arguments)]
fn box_edge(top: bool, left: usize, right: usize, left_label: Option<&str>, right_label: Option<&str>, left_tag: Option<&str>, right_tag: Option<&str>, theme: &Theme) -> Line<'static> {
    let text = colour("text", theme);
    let pane = |spans: &mut Vec<Span<'static>>, span: usize, label: Option<&str>, tag: Option<&str>| {
        let mut used = 0;
        if let Some(label) = label {
            let label = format!(" {} ", option_list::truncate(label, span.saturating_sub(2).max(1)));
            used += width_of(&label);
            spans.push(Span::styled(label, text));
        }
        let tag = tag.map(|tag| format!(" {} ", option_list::truncate(tag, span.saturating_sub(used + 2)))).unwrap_or_default();
        spans.push(Span::styled("\u{2500}".repeat(span.saturating_sub(used + width_of(&tag))), text));
        if !tag.is_empty() {
            spans.push(Span::styled(tag, theme.dim_style()));
        }
    };
    let (start, tee, end) = if top { ("\u{256d}", "\u{252c}", "\u{256e}") } else { ("\u{2570}", "\u{2534}", "\u{256f}") };
    let mut spans = vec![Span::raw("  "), Span::styled(start, text)];
    pane(&mut spans, left + 2, left_label, left_tag);
    spans.push(Span::styled(tee, text));
    pane(&mut spans, right + 2, right_label, right_tag);
    spans.push(Span::styled(end, text));
    Line::from(spans)
}

fn phase_glyph(view: &progress::PhaseView, index: usize) -> String {
    match view.status {
        progress::PhaseStatus::Done => "\u{2714}".into(),
        progress::PhaseStatus::Failed => "\u{2718}".into(),
        _ => (index + 1).to_string(),
    }
}

fn phase_count_text(view: &progress::PhaseView) -> String {
    if view.agents.is_empty() { String::new() } else { format!("{}/{}", view.done, view.agents.len()) }
}

fn phase_colour(view: &progress::PhaseView, selected: bool, theme: &Theme) -> Option<Style> {
    if selected { return Some(colour("permission", theme)); }
    match view.status {
        progress::PhaseStatus::Done => Some(colour("success", theme)),
        progress::PhaseStatus::Failed => Some(colour("error", theme)),
        _ => None,
    }
}

fn phase_cells(view: &progress::PhaseView, index: usize, selected_at: usize, on_phases: bool, width: usize, theme: &Theme) -> Vec<Span<'static>> {
    let selected = index == selected_at;
    let glyph = phase_glyph(view, index);
    let count = phase_count_text(view);
    let prefix = if on_phases && selected { "\u{276f} " } else { "  " };
    let used = width_of(prefix) + width_of(&glyph) + 1;
    let extra = if count.is_empty() { 0 } else { 1 + width_of(&count) };
    let title = option_list::truncate(&display_text(&view.title), width.saturating_sub(used + extra).max(1));
    let pad = width.saturating_sub(used + width_of(&title) + extra);
    let glyph_style = phase_colour(view, selected, theme).unwrap_or_else(|| theme.dim_style());
    let title_style = if selected {
        colour("permission", theme)
    } else if view.status == progress::PhaseStatus::NotStarted {
        theme.dim_style()
    } else {
        Style::default()
    };
    let mut segs = vec![
        Span::styled(prefix, if selected { colour("permission", theme) } else { Style::default() }),
        Span::styled(glyph, glyph_style),
        Span::raw(" "),
        Span::styled(title, title_style),
        Span::raw(" ".repeat(pad)),
    ];
    if !count.is_empty() {
        segs.push(Span::raw(" "));
        segs.push(Span::styled(count, if selected { colour("permission", theme) } else { theme.dim_style() }));
    }
    segs
}

fn stacked_phase_row(view: &progress::PhaseView, index: usize, selected: bool, theme: &Theme) -> Line<'static> {
    const COLUMNS: usize = 17;
    let pointer = if selected { "\u{276f}" } else { " " };
    let glyph = phase_glyph(view, index);
    let used = width_of(pointer) + 1 + width_of(&glyph) + 1;
    let title = option_list::truncate(&display_text(&view.title), COLUMNS.saturating_sub(used).max(1));
    let pad = COLUMNS.saturating_sub(used + width_of(&title));
    let finished = matches!(view.status, progress::PhaseStatus::Done | progress::PhaseStatus::Failed);
    let accent = phase_colour(view, selected, theme);
    let shade = accent.unwrap_or_else(|| if finished { Style::default() } else { theme.dim_style() });
    Line::from(vec![
        Span::raw("  "),
        Span::styled(pointer, if selected { colour("permission", theme) } else { Style::default() }),
        Span::raw(" "),
        Span::styled(glyph, accent.unwrap_or_else(|| theme.dim_style())),
        Span::raw(" "),
        Span::styled(title, shade),
        Span::raw(" ".repeat(pad)),
        Span::styled(phase_count_text(view), shade),
    ])
}

fn agent_kind(agent: &progress::Agent, active: bool) -> &'static str {
    use progress::State::*;
    match agent.state {
        Done => "done",
        Error => "failed",
        Stopped if agent.skipped => "skipped",
        Stopped => "interrupted",
        Queued | Running if !active => "interrupted",
        Queued => "queued",
        Running => "running",
    }
}

fn label_width(agents: &[(usize, &progress::Agent)], room: usize) -> usize {
    let cap = 40.min(room.saturating_sub(30).max(22)).min(room.min(room.saturating_sub(7).max(12)).max(4));
    let widest = agents.iter().map(|(_, agent)| width_of(&display_text(&agent.label))).max().unwrap_or(0);
    widest.max(12).min(cap)
}

#[allow(clippy::too_many_arguments)]
fn agent_cells(agent: &progress::Agent, selected: bool, width: usize, label: usize, reserved: usize, active: bool, theme: &Theme) -> Vec<Span<'static>> {
    let kind = agent_kind(agent, active);
    let (glyph, glyph_colour) = match kind {
        "done" => ("\u{2714}", "success"),
        "failed" => ("\u{2718}", "error"),
        "skipped" => ("\u{2718}", "subtle"),
        "running" => (if cfg!(target_os = "macos") { "\u{23fa}" } else { "\u{25cf}" }, "subtle"),
        _ => ("\u{25cc}", "subtle"),
    };
    let name = option_list::truncate(&display_text(&agent.label), label);
    let pad = label.saturating_sub(width_of(&name));
    let unfinished = matches!(kind, "queued" | "running");
    let mut segs = vec![
        Span::styled(glyph, colour(glyph_colour, theme)),
        Span::raw(" "),
        Span::styled(format!("{name}{}", " ".repeat(pad)), if selected { colour("permission", theme) } else if unfinished { theme.dim_style() } else { Style::default() }),
        Span::raw(" "),
    ];
    let room = width.saturating_sub(label + reserved);
    if room == 0 {
        return segs;
    }
    let now = now_ms();
    let mut stats = Vec::new();
    if agent.started_at.is_some() {
        stats.push(format!("{} tokens", crate::model::unknown::window_label(agent.tokens)));
    }
    if kind == "running" && now.saturating_sub(agent.last_progress_at) >= 30_000 {
        stats.push(format!("idle {}", super::bash_footer::duration_text(now.saturating_sub(agent.last_progress_at) / 1000 * 1000, false)));
    }
    match kind {
        "queued" => stats.push("queued".into()),
        "interrupted" => stats.push("stopped".into()),
        "skipped" => stats.push("skipped".into()),
        "failed" => stats.push("failed".into()),
        _ => {}
    }
    let stats = stats.join(" \u{b7} ");
    let elapsed = agent.started_at.map(|started| if kind == "running" { now.saturating_sub(started) } else { agent.last_progress_at.saturating_sub(started) });
    let time = elapsed.map(|ms| {
        let text = option_list::truncate(&age(ms), room);
        format!("{text:>width$}", width = 6.min(room))
    }).unwrap_or_default();
    let left = if time.is_empty() { room } else { room.saturating_sub(width_of(&time) + 1) };
    let stats = option_list::truncate(&stats, left);
    let style = if selected { colour("permission", theme) } else { theme.dim_style() };
    let pad = room.saturating_sub(width_of(&stats) + width_of(&time));
    segs.extend([Span::styled(stats, style), Span::raw(" ".repeat(pad)), Span::styled(time, style)]);
    segs
}

fn agent_status(state: progress::State, cached: bool) -> (&'static str, &'static str) {
    match state {
        progress::State::Queued => ("○", "queued"),
        progress::State::Running => ("●", "running"),
        progress::State::Done if cached => ("✓", "cached"),
        progress::State::Done => ("✓", "done"),
        progress::State::Error => ("✗", "failed"),
        progress::State::Stopped => ("○", "stopped"),
    }
}

pub(super) enum Action {
    Resume(String),
    Saved(String),
    Dismissed,
}

pub(super) const DISMISSED: &str = "Dynamic workflows dialog dismissed";

struct SaveDialog {
    name: InputState,
    scope: save::Scope,
    overwrite: Option<save::Confirmation>,
    error: Option<String>,
}

impl SaveDialog {
    fn new(name: &str) -> Self {
        let mut input = InputState::new();
        input.insert_str(name);
        Self { name: input, scope: save::Scope::default(), overwrite: None, error: None }
    }

    fn clear_messages(&mut self) {
        self.overwrite = None;
        self.error = None;
    }

    fn edit(&mut self, key: KeyEvent) {
        let field = &mut self.name;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Tab | KeyCode::BackTab => {
                self.scope = match self.scope { save::Scope::Project => save::Scope::User, save::Scope::User => save::Scope::Project };
            }
            KeyCode::Char('a') if ctrl => { field.home(); return; }
            KeyCode::Char('e') if ctrl => { field.end(); return; }
            KeyCode::Char('u') if ctrl => field.replace(0, field.cursor, ""),
            KeyCode::Char(ch) if !ctrl && !ch.is_control() && field.text.len() < 4096 => field.insert(ch),
            KeyCode::Backspace => field.backspace(),
            KeyCode::Delete => field.delete(),
            KeyCode::Home => { field.home(); return; }
            KeyCode::End => { field.end(); return; }
            KeyCode::Left => { field.left(); return; }
            KeyCode::Right => { field.right(); return; }
            _ => return,
        }
        self.clear_messages();
    }

    fn draw(&self, width: usize, theme: &Theme, fullscreen: bool) -> Vec<Line<'static>> {
        let accent = Style::default().fg(theme.suggestion);
        let dim = theme.dim_style();
        let inner = width.saturating_sub(2).max(1);
        let field = &self.name;
        let slug = save::normalize(&field.text);
        let (scope, preview) = match self.scope {
            save::Scope::Project => ("Project", format!(".claude/workflows/{slug}.js")),
            save::Scope::User => ("User", crate::config::config_dir().join("workflows").join(format!("{slug}.js")).display().to_string()),
        };
        let clip = super::option_list::truncate;
        let preview = display_text(&preview);
        let cursor = field.text.char_indices().nth(field.cursor).map_or(field.text.len(), |(index, _)| index);
        let (left, right) = field.text.split_at(cursor);
        let under = bun_width::graphemes::graphemes(right).next().unwrap_or(" ");
        let tail = right.strip_prefix(under).unwrap_or(right);
        let left_room = inner.saturating_sub(4 + bun_width::width(under));
        let mut start = 0;
        let mut used = bun_width::width(left);
        for (index, cluster) in bun_width::graphemes::indices(left) {
            if used <= left_room { break; }
            used -= bun_width::width(cluster);
            start = index + cluster.len();
        }
        let mut lines = vec![
            Line::from(Span::styled((if fullscreen { "▔" } else { "─" }).repeat(width), accent)),
            Line::from(Span::styled("  Save dynamic workflow", accent.add_modifier(Modifier::BOLD))),
            Line::from(Span::styled(format!("  {}", clip(&format!("{scope} scope · {preview}"), inner)), dim)),
            Line::default(),
            Line::from("  Workflow name"),
            Line::from(vec![Span::raw("  > "), Span::raw(left[start..].to_owned()),
                Span::styled(under.to_owned(), Style::default().add_modifier(Modifier::REVERSED)),
                Span::raw(clip(tail, left_room.saturating_sub(used)))]),
        ];
        let feedback = if let Some(overwrite) = &self.overwrite {
            let path = display_text(&overwrite.path.display().to_string());
            Some((format!("{path} already exists. Press Enter again to overwrite, or change the name."), Style::default().fg(theme.warning)))
        } else {
            self.error.as_ref().map(|error| (display_text(error), Style::default().fg(theme.error)))
        };
        if let Some((feedback, style)) = feedback {
            for row in super::misc_panels::wrap(&feedback, inner) {
                lines.push(Line::from(Span::styled(format!("  {row}"), style)));
            }
        }
        lines.push(Line::default());
        let verb = if self.overwrite.is_some() { "overwrite" } else { "save" };
        lines.push(Line::from(Span::styled(format!("  tab to switch scope · enter to {verb} · esc to cancel"), dim)));
        lines
    }
}

#[derive(Default)]
pub(super) struct Workflows {
    entries: Vec<Workflow>,
    pub open: bool,
    selected: usize,
    scroll: option_list::Scroll,
    view: View,
    detail: Detail,
    notice: Option<String>,
    session: Option<String>,
    save: Option<SaveDialog>,
    agent_target: Option<(usize, String)>,
    loading: Option<std::sync::mpsc::Receiver<Vec<history::Snapshot>>>,
    pub command: bool,
    pub(super) resumes: super::workflow_resume::Resumes,
}

impl Workflows {
    fn update_running(&mut self, task: &TaskInfo) {
        if task.task_type != "local_workflow" || task.task_id.is_empty()
            || !task.task_id.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        {
            return;
        }
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.task_id == task.task_id) {
            entry.description = display_text(&task.description);
            return;
        }
        let prior = self.entries.iter().position(|entry| !task.run_id.is_empty() && entry.run_id == task.run_id);
        let entry = Workflow {
            task_id: task.task_id.clone(),
            run_id: display_text(&task.run_id),
            description: display_text(&task.description),
            name: None,
            status: "running".into(),
            start_time: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64,
            duration_ms: 0,
            agent_count: 0,
            total_tokens: 0,
            progress: progress::Rows::default(),
            script: None,
        };
        self.insert_live(entry, prior);
    }

    fn insert_live(&mut self, entry: Workflow, prior: Option<usize>) {
        let keep_focus = self.open && !self.entries.is_empty();
        let replaced_selection = prior == Some(self.selected);
        if let Some(at) = prior {
            self.entries.remove(at);
            if at < self.selected {
                self.selected -= 1;
            }
        }
        let at = self.entries.partition_point(|other| other.start_time >= entry.start_time);
        self.entries.insert(at, entry);
        if !keep_focus {
            self.selected = 0;
        } else if replaced_selection {
            self.selected = at;
            self.detail = Detail::default();
            self.notice = None;
            self.save = None;
            self.agent_target = None;
        } else if at <= self.selected {
            self.selected += 1;
        }
    }

    pub fn sync_running(&mut self, rt: &Runtime) {
        for task in rt.running_tasks() {
            self.update_running(&task);
        }
    }

    pub fn observe(&mut self, event: &Value) {
        let subtype = event.get("subtype").and_then(Value::as_str).unwrap_or("");
        if subtype == "background_tasks_changed" {
            if let Some(tasks) = event.get("tasks").and_then(Value::as_array) {
                for task in tasks {
                    self.observe_task(task);
                }
            }
            return;
        }
        let task_type = event.get("task_type").and_then(Value::as_str);
        if task_type.is_some_and(|kind| kind != "local_workflow") {
            return;
        }
        let run_id = event.get("run_id").and_then(Value::as_str);
        let workflow_run = run_id.is_some_and(crate::workflow::valid_run_id);
        let workflow_summary = subtype == "task_notification"
            && event.get("summary").and_then(Value::as_str).is_some_and(|summary| {
                summary.starts_with("Dynamic workflow \"") || summary.starts_with("Workflow \"")
            })
            && event.get("task_id").and_then(Value::as_str).and_then(|id| id.strip_prefix('w'))
                .is_some_and(|id| matches!(id.len(), 8 | 32) && id.bytes().all(|byte| byte.is_ascii_hexdigit()));
        let workflow = task_type == Some("local_workflow")
            || (task_type.is_none() && (workflow_run || workflow_summary));
        let known = event.get("task_id").and_then(Value::as_str)
            .is_some_and(|id| self.entries.iter().any(|entry| entry.task_id == id));
        let different_task = !known && run_id.is_some_and(|run| self.entries.iter().any(|entry| entry.run_id == run));
        if workflow && matches!(subtype, "task_started" | "task_updated" | "task_notification")
            && (subtype == "task_started" || (!known && !different_task))
        {
            self.observe_task(&serde_json::json!({
                "task_type": "local_workflow",
                "task_id": event.get("task_id"),
                "run_id": run_id,
                "description": event.get("description").and_then(Value::as_str).unwrap_or("Dynamic workflow"),
            }));
        }
        let Some(id) = event.get("task_id").and_then(Value::as_str) else { return };
        let Some(entry) = self.entries.iter_mut().find(|entry| entry.task_id == id) else { return };
        if let Some(name) = event.get("workflow_name").and_then(Value::as_str) {
            entry.name = Some(display_text(name));
        }
        if matches!(subtype, "task_updated" | "task_notification") {
            if let Some(status) = event.pointer("/patch/status").or_else(|| event.get("status")).and_then(Value::as_str) {
                // The notification calls the patch's "killed" state "stopped".
                entry.status = if status == "stopped" { "killed".into() } else { display_text(status) };
            }
            if let Some(end) = event.pointer("/patch/end_time").and_then(Value::as_u64) {
                entry.duration_ms = end.saturating_sub(entry.start_time);
            }
        }
    }

    fn observe_task(&mut self, task: &Value) {
        if task.get("task_type").and_then(Value::as_str) != Some("local_workflow") {
            return;
        }
        let Some(task_id) = task.get("task_id").and_then(Value::as_str) else { return };
        if task_id.is_empty() || !task_id.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_') {
            return;
        }
        self.update_running(&TaskInfo {
            task_id: task_id.to_string(),
            run_id: task.get("run_id").and_then(Value::as_str).unwrap_or("").to_string(),
            description: task.get("description").and_then(Value::as_str).unwrap_or("").to_string(),
            task_type: "local_workflow".into(),
            subagent_type: None,
        });
    }

    fn merge_history(&mut self, snapshots: Vec<history::Snapshot>) {
        for row in snapshots {
            let at = self.entries.iter().position(|entry| entry.run_id == row.run_id);
            if let Some(at) = at {
                let current = &self.entries[at];
                // History can finish loading after a newer attempt has already ended.
                if is_running(&current.status) || current.status == "paused"
                    || (current.task_id != row.task_id && current.start_time >= row.start_time)
                {
                    continue;
                }
            }
            let entry = Workflow {
                task_id: display_text(&row.task_id),
                run_id: row.run_id,
                description: display_text(&row.summary),
                name: row.workflow_name.as_deref().map(display_text),
                status: row.status,
                start_time: row.start_time,
                duration_ms: row.duration_ms,
                agent_count: row.agent_count,
                total_tokens: row.total_tokens,
                progress: row.progress,
                script: row.script,
            };
            match at {
                Some(at) => self.entries[at] = entry,
                None => self.entries.push(entry),
            }
        }
        self.entries.sort_by_key(|entry| std::cmp::Reverse(entry.start_time));
    }

    fn prepare_session(&mut self, rt: &Runtime) {
        let session = rt.current_conversation_id().ok();
        if self.session.is_some() && self.session != session {
            self.entries.clear();
            self.selected = 0;
        }
        self.session = session;
    }

    pub(super) fn open_live(&mut self, rt: &Runtime, task_id: &str) -> bool {
        let Some(task) = rt.running_tasks().into_iter()
            .find(|task| task.task_type == "local_workflow" && task.task_id == task_id)
        else {
            return false;
        };
        self.prepare_session(rt);
        self.update_running(&task);
        let Some(index) = self.entries.iter().position(|entry| entry.task_id == task_id) else {
            return false;
        };
        self.show(View::Detail, index);
        self.command = false;
        true
    }

    pub fn open(&mut self, rt: &Runtime) {
        self.prepare_session(rt);
        self.sync_running(rt);
        self.show(View::List, 0);
        let dir = self.session.as_deref().and_then(|id| history::directory(rt, id));
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(dir.map(|dir| history::read_directory(&dir)).unwrap_or_default());
        });
        self.loading = Some(rx);
        self.command = true;
    }

    fn poll_history(&mut self) {
        let Some(loading) = &self.loading else { return };
        let snapshots = match loading.try_recv() {
            Ok(snapshots) => snapshots,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Vec::new(),
        };
        self.loading = None;
        self.merge_history(snapshots);
        self.show(if self.entries.len() == 1 { View::Detail } else { View::List }, 0);
    }

    fn show(&mut self, view: View, selected: usize) {
        self.open = true;
        self.view = view;
        self.detail = Detail::default();
        self.notice = None;
        self.save = None;
        self.agent_target = None;
        self.selected = selected;
    }

    pub(super) fn typing(&self) -> bool {
        self.save.is_some()
    }

    pub(super) fn paste(&mut self, text: &str) {
        let Some(dialog) = self.save.as_mut() else { return };
        let field = &mut dialog.name;
        let text: String = text.chars().take(512).collect();
        if field.text.len() < 4096 {
            field.insert_str(&display_text(&text));
            dialog.clear_messages();
        }
    }

    fn can_save(&self, rt: &Runtime) -> bool {
        self.entries.get(self.selected).zip(self.session.as_deref()).is_some_and(|(entry, session)| {
            crate::workflow::has_panel_script(rt, session, &entry.run_id, &entry.task_id, entry.script.is_some())
        })
    }

    fn can_resume(&self, rt: &Runtime) -> bool {
        self.entries.get(self.selected).zip(self.session.as_deref()).is_some_and(|(entry, session)| {
            resumable_status(&entry.status) && crate::workflow::can_resume(rt, session, &entry.run_id, &entry.task_id)
        })
    }

    pub(super) fn handle_key(&mut self, event: KeyEvent, rt: &Runtime) -> Option<Action> {
        let key = event.code;
        let agent_target = self.agent_target.take();
        if event.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::SUPER) {
            return None;
        }
        self.poll_history();
        if self.loading.is_some() {
            if key == KeyCode::Esc {
                self.loading = None;
                return self.close();
            }
            return None;
        }
        if self.save.is_some() {
            match key {
                KeyCode::Esc => self.save = None,
                KeyCode::Enter if event.modifiers.is_empty() && event.kind == KeyEventKind::Press => {
                    // Re-read by attempt on each submission, including overwrite.
                    let entry = &self.entries[self.selected];
                    let session = self.session.as_deref().expect("save dialog has a session");
                    let dialog = self.save.as_mut().expect("open save dialog");
                    let confirmed = dialog.overwrite.take();
                    let name = &dialog.name.text;
                    let result = crate::workflow::script_for_panel(rt, session, &entry.run_id, &entry.task_id, entry.script.as_ref())
                        .and_then(|script| save::save(dialog.scope, &rt.cwd(), name, &script, confirmed));
                    match result {
                        Ok(save::Saved::Written(path, name)) => {
                            self.save = None;
                            self.open = false;
                            let path = display_text(&path.display().to_string());
                            return Some(Action::Saved(format!(
                                "Saved workflow to {path}. Run it as /{name} or Workflow({{name: \"{name}\"}}) in future sessions."
                            )));
                        }
                        Ok(save::Saved::Exists(confirm)) => {
                            dialog.error = None;
                            dialog.overwrite = Some(confirm);
                        }
                        Err(error) => dialog.error = Some(error.to_string()),
                    }
                }
                _ => self.save.as_mut().expect("open save dialog").edit(event),
            }
            return None;
        }
        if event.modifiers.contains(KeyModifiers::CONTROL) {
            return None;
        }
        if key == KeyCode::Char('s') && self.can_save(rt) {
            let entry = &self.entries[self.selected];
            let default = entry.name.clone().unwrap_or_else(|| save::normalize(&entry.description));
            self.save = Some(SaveDialog::new(&default));
            return None;
        }
        if key == KeyCode::Char('p') && event.kind == KeyEventKind::Press {
            if let Some(entry) = self.entries.get(self.selected).filter(|entry| resumable_status(&entry.status)) {
                if let Some(prompt) = crate::workflow::resume_from_panel(rt, &entry.run_id, &entry.task_id) {
                    self.open = false;
                    return Some(Action::Resume(prompt));
                }
            } else if self.view != View::List {
                self.control_run(key, rt);
            }
            return None;
        }
        if self.view != View::List {
            match key {
                KeyCode::Esc | KeyCode::Left => {
                    if !self.detail.back() {
                        if self.view == View::DetailFromList { self.view = View::List; } else { return self.close(); }
                    }
                }
                KeyCode::Char(' ') => return self.close(),
                KeyCode::Char('x') if self.detail.focus == Focus::Phases => self.control_run(key, rt),
                KeyCode::Char('x' | 'r') if self.detail.focus != Focus::Phases && event.kind == KeyEventKind::Press => {
                    if let Some(((index, agent), (entry, session))) = agent_target.zip(self.entries.get(self.selected).zip(self.session.as_deref())) {
                        let action = if key == KeyCode::Char('x') { progress::AgentAction::Skip } else { progress::AgentAction::Retry };
                        if !crate::workflow::control_agent(rt, session, &entry.run_id, &entry.task_id, index, &agent, action) {
                            self.notice = Some("This agent attempt is no longer running.".into());
                        }
                    }
                }
                _ => {
                    if let Some(entry) = self.entries.get(self.selected) {
                        entry.with_rows(rt, self.session.as_deref(), |rows| self.detail.handle(key, rows));
                    }
                }
            }
            return None;
        }
        let key = match option_list::read_key(self.entries.len(), &self.scroll, &mut self.selected, event) {
            Some(event) => event.code,
            None => return None,
        };
        match key {
            KeyCode::Esc => return self.close(),
            KeyCode::Enter | KeyCode::Right if !self.entries.is_empty() => {
                self.detail = Detail::default();
                self.view = View::DetailFromList;
            }
            KeyCode::Up | KeyCode::Char('k') => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => self.selected = (self.selected + 1).min(self.entries.len().saturating_sub(1)),
            KeyCode::Char('x') => self.control_run(key, rt),
            _ => {}
        }
        None
    }

    fn close(&mut self) -> Option<Action> {
        self.open = false;
        Some(Action::Dismissed)
    }

    fn control_run(&mut self, key: KeyCode, rt: &Runtime) {
        let Some(entry) = self.entries.get_mut(self.selected).filter(|entry| entry.status == "running") else { return };
        let pausing = key == KeyCode::Char('p');
        let stopping = if pausing { crate::workflow::pause(rt, &entry.task_id) } else { crate::workflow::stop_by_user(rt, &entry.task_id) };
        if stopping.is_some() {
            entry.status = if pausing { "pausing" } else { "stopping" }.into();
            self.notice = None;
        } else {
            self.notice = Some("Workflow is no longer running.".into());
        }
    }

    pub fn lines(&mut self, rt: &Runtime, width: u16, height: u16, theme: &Theme, fullscreen: bool) -> Vec<Line<'static>> {
        self.agent_target = None;
        self.poll_history();
        if let Some(dialog) = &self.save {
            return dialog.draw(width as usize, theme, fullscreen);
        }
        if self.loading.is_some() {
            return loading_lines(width as usize, theme, fullscreen);
        }
        if self.view == View::List || self.entries.is_empty() {
            return self.list_lines(rt, width as usize, height as usize, theme, fullscreen);
        }
        self.detail_lines(rt, width as usize, height as usize, theme, fullscreen)
    }

    fn detail_lines(&mut self, rt: &Runtime, columns: usize, height: usize, theme: &Theme, fullscreen: bool) -> Vec<Line<'static>> {
        let dim = theme.dim_style();
        let accent = Style::default().fg(theme.suggestion);
        let width = columns.saturating_sub(4).max(24);
        let room = if fullscreen { height.saturating_sub(3) } else { height.saturating_sub(9).max(12) };
        let tight = room < 18;
        let spare = if fullscreen { 0 } else { 2 };
        let least = (if tight { 9 } else { 13 }).max(room.min(height.saturating_sub(5))).saturating_sub(spare);
        let most = (if tight { 9 } else { 12 }).max(room).saturating_sub(spare);
        let mut body: Vec<Line<'static>> = Vec::new();
        let mut has_progress = false;
        let mut card = (false, false);
        let mut grow_at = 0;
        {
            let entry = &self.entries[self.selected.min(self.entries.len() - 1)];
            let label = entry.name.as_deref().unwrap_or(&entry.description);
            body.push(Line::from(vec![Span::raw("  "), Span::styled(option_list::truncate(label, width), Style::default().add_modifier(Modifier::BOLD))]));
            let paused = session_progress(rt, self.session.as_deref(), entry).and_then(|progress| progress.limit_wait());
            let active = entry.status == "running";
            entry.with_rows(rt, self.session.as_deref(), |rows| {
                let (subtext, stats) = header(entry, rows, paused, now_ms());
                let room_for_text = width.saturating_sub(2 + width_of(&stats));
                let subtext = option_list::truncate(&subtext, room_for_text);
                let pad = width.saturating_sub(width_of(&subtext) + width_of(&stats));
                body.push(Line::from(vec![Span::raw("  "), Span::styled(subtext, dim), Span::raw(" ".repeat(pad)), Span::styled(stats, dim)]));
                if !tight {
                    body.push(Line::default());
                }
                has_progress = !rows.phase_views().is_empty();
                let (grow, scrolls, expandable) = self.detail.panes(&mut body, rows, width, room, active, theme);
                grow_at = grow;
                card = (scrolls, expandable);
                if active {
                    self.agent_target = self.detail.control_target(rows);
                }
            });
        }
        if let Some(notice) = &self.notice {
            body.push(Line::from(Span::styled(format!("  {notice}"), dim)));
            grow_at = body.len();
        }
        let running = self.entries.get(self.selected).is_some_and(|entry| entry.status == "running");
        let resumable = self.can_resume(rt);
        let back = self.view == View::DetailFromList || self.detail.focus != Focus::Phases;
        let focus = self.detail.focus;
        let controls_agent = self.agent_target.is_some();
        let filter = self.detail.filter.filter(|_| focus != Focus::Phases).map(filter_name);
        let (card_scrolls, card_expandable) = card;
        let mut hints: Vec<(&str, String)> = [
            ("up", if focus == Focus::Card { Some("↑/↓ to switch agent".to_string()) } else { has_progress.then(|| "↑/↓ to navigate".to_string()) }),
            ("j", (focus == Focus::Card && card_scrolls).then(|| "j/k to scroll".to_string())),
            ("x", if controls_agent {
                Some("x to stop".to_string())
            } else {
                (running && focus == Focus::Phases).then(|| if width < 40 { "x to stop" } else { "x to stop workflow" }.to_string())
            }),
            ("r", controls_agent.then(|| "r to restart".to_string())),
            ("p", if running { Some("p to pause".to_string()) } else { resumable.then(|| "p to resume".to_string()) }),
            ("f", (focus == Focus::Agents && has_progress).then(|| filter.map_or_else(|| "f to filter".to_string(), |label| format!("f to filter ({label})")))),
            ("s", self.can_save(rt).then(|| "s to save".to_string())),
            ("enter", if focus == Focus::Card {
                card_expandable.then(|| if self.detail.card_expanded { "enter to collapse" } else { "enter to expand" }.to_string())
            } else {
                has_progress.then(|| "enter to view".to_string())
            }),
            ("escape", Some(if back { "esc to go back" } else { "esc to close" }.to_string())),
        ].into_iter().filter_map(|(chord, text)| Some((chord, text?))).collect();
        let joined = |hints: &[(&str, String)]| hints.iter().map(|(_, text)| text.as_str()).collect::<Vec<_>>().join(" · ");
        for chord in ["up", "enter", "s", "f", "p", "r", "j"] {
            if crate::terminal_setup::screen_reader() || width_of(&joined(&hints)) < width {
                break;
            }
            hints.retain(|(key, _)| *key != chord);
        }
        let footer = Line::from(vec![Span::raw("  "), Span::styled(option_list::truncate(&joined(&hints), width), dim)]);
        // The body grows into the rows the dialog is given (`flexGrow`) and
        // is cut where it would overflow them, keeping the footer.
        let fixed = usize::from(fullscreen) + 1;
        let filled = body.len() + fixed;
        if filled < least {
            let at = grow_at.min(body.len());
            body.splice(at..at, std::iter::repeat_n(Line::default(), least - filled));
        } else if filled > most {
            body.truncate(most.saturating_sub(fixed));
        }
        let mut lines = vec![Line::from(Span::styled((if fullscreen { "▔" } else { "─" }).repeat(columns), accent))];
        lines.extend(body);
        if fullscreen {
            lines.push(Line::default());
        }
        lines.push(footer);
        lines
    }

    fn list_lines(&self, rt: &Runtime, width: usize, height: usize, theme: &Theme, fullscreen: bool) -> Vec<Line<'static>> {
        let dim = theme.dim_style();
        let accent = Style::default().fg(theme.suggestion);
        let inner = width.saturating_sub(4).max(1);
        let mut out = frame(width, theme, fullscreen);
        let running = self.entries.iter().filter(|entry| is_running(&entry.status)).count();
        let subtitle: Vec<String> = [(running, "running"), (self.entries.len() - running, "completed")]
            .into_iter()
            .filter(|&(count, _)| count > 0)
            .map(|(count, word)| format!("{count} {word}"))
            .collect();
        if !subtitle.is_empty() {
            out.push(Line::from(vec![Span::raw("  "), Span::styled(subtitle.join(" \u{b7} "), dim)]));
        }
        out.push(Line::default());
        let (declaration, enter) = if self.entries.is_empty() {
            for text in ["No dynamic workflows yet", "Ask Claude to run a workflow and it shows here"] {
                out.push(Line::from(vec![Span::raw("  "), Span::styled(text, dim)]));
            }
            (super::hints::Declaration::empty_list(), None)
        } else {
            let now = now_ms();
            let rows: Vec<option_list::Row> = self.entries.iter()
                .map(|entry| option_list::Row::Item(entry.with_rows(rt, self.session.as_deref(), |rows| list_item(entry, rows, now, theme))))
                .collect();
            let cursor = self.selected.min(self.entries.len() - 1);
            let visible = option_list::visible_rows(height, 6, fullscreen);
            for line in option_list::render(&rows, cursor, false, visible, inner, theme, accent, &self.scroll) {
                out.push(option_list::indent("  ", line));
            }
            let stop = if self.entries[cursor].status == "running" { "stop" } else { "" };
            let resume = if self.can_resume(rt) { "resume" } else { "" };
            let save = if self.can_save(rt) { "save" } else { "" };
            (super::hints::list_declaration(self.entries.len(), true, &[("x", stop), ("p", resume), ("s", save)]), Some("view"))
        };
        out.push(Line::default());
        let text = super::hints::dialog_row(&[declaration], Vec::new(), enter, Some("close"), Some(inner));
        out.push(Line::from(vec![Span::raw("  "), Span::styled(text, dim)]));
        out
    }
}

fn frame(width: usize, theme: &Theme, fullscreen: bool) -> Vec<Line<'static>> {
    let accent = if fullscreen { Style::default().fg(theme.suggestion) } else { Style::default() };
    vec![
        Line::from(Span::styled((if fullscreen { "\u{2594}" } else { "\u{2500}" }).repeat(width), accent)),
        Line::from(vec![Span::raw("  "), Span::styled("Dynamic workflows", accent.add_modifier(Modifier::BOLD))]),
    ]
}

fn loading_lines(width: usize, theme: &Theme, fullscreen: bool) -> Vec<Line<'static>> {
    let mut out = frame(width, theme, fullscreen);
    out.push(Line::default());
    out.push(Line::from(vec![
        Span::raw("  "),
        Span::styled(super::mcp_panel::spinner_frame(), Style::default().fg(theme.text)),
        Span::raw(" Loading dynamic workflow history\u{2026}"),
    ]));
    out.push(Line::default());
    let text = super::hints::dialog_row(&[], Vec::new(), None, Some("close"), Some(width.saturating_sub(4).max(1)));
    out.push(Line::from(vec![Span::raw("  "), Span::styled(text, theme.dim_style())]));
    out
}

fn is_running(status: &str) -> bool {
    matches!(status, "running" | "stopping" | "pausing")
}

/// A run `p` picks up again: paused, failed, or stopped (`killed`).
fn resumable_status(status: &str) -> bool {
    matches!(status, "paused" | "failed" | "killed")
}

use crate::util::now_ms;

fn list_item(entry: &Workflow, rows: &progress::Rows, now: u64, theme: &Theme) -> option_list::Item {
    let elapsed = if is_running(&entry.status) { now.saturating_sub(entry.start_time) } else { entry.duration_ms };
    let (agents, tokens) = if rows.agents.is_empty() { (entry.agent_count, entry.total_tokens) } else { (rows.agents.len(), rows.usage().0) };
    let (icon, icon_style) = match status_icon(&entry.status, theme) {
        Some((icon, style)) => (Some(icon.to_string()), Some(style)),
        None => (None, None),
    };
    option_list::Item {
        icon,
        icon_style,
        label: entry.name.clone().unwrap_or_else(|| entry.description.clone()),
        meta: vec![
            super::bash_footer::duration_text(elapsed, false),
            if agents > 0 { format!("{agents} {}", if agents == 1 { "agent" } else { "agents" }) } else { String::new() },
            if tokens > 0 { format!("{} tokens", crate::model::unknown::window_label(tokens)) } else { String::new() },
        ],
        description: None,
    }
}

fn status_icon(status: &str, theme: &Theme) -> Option<(&'static str, Style)> {
    let dim = theme.dim_style();
    let running = if cfg!(target_os = "macos") { "\u{23fa}" } else { "\u{25cf}" };
    Some(match status {
        "pending" => ("\u{25ef}", dim),
        "paused" => ("\u{25ef}", dim.patch(crate::terminal_io::screen_reader::spoken("paused:"))),
        "running" | "stopping" | "pausing" => (running, dim),
        "completed" => ("\u{2714}", Style::default().fg(theme.success)),
        "failed" => ("\u{2718}", Style::default().fg(theme.error)),
        "killed" => ("\u{2718}", Style::default().fg(theme.error).patch(crate::terminal_io::screen_reader::spoken("stopped:"))),
        _ => return None,
    })
}

fn session_progress(rt: &Runtime, session: Option<&str>, entry: &Workflow) -> Option<std::sync::Arc<progress::Tracker>> {
    session.and_then(|id| crate::workflow::progress_for(rt, id, &entry.run_id, &entry.task_id))
}

pub(super) fn result_row(workflows: &Workflows, rt: &Runtime, result: Option<&Value>, cwd: &std::path::Path, theme: &Theme) -> Vec<Span<'static>> {
    if let Some(spans) = workflows.ended_result_row(rt, result, theme) {
        return spans;
    }
    let task_id = result.and_then(|result| result.get("taskId")).and_then(Value::as_str);
    let live = task_id.is_some_and(|id| {
        rt.running_tasks().iter().any(|task| task.task_type == "local_workflow" && task.task_id == id)
            || workflows.entries.iter().any(|entry| entry.task_id == id && entry.status == "paused")
    });
    if live {
        return running_spans(crate::effort_command::session_start_size_guideline(cwd), theme);
    }
    vec![Span::styled("/workflows", Style::default().fg(theme.suggestion)), Span::raw(" to view dynamic workflow runs")]
}

fn plain(text: &str) -> String {
    static HIDDEN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"[\p{Cc}\p{Cf}\p{Default_Ignorable_Code_Point}\x{2028}\x{2029}]").expect("hidden characters pattern")
    });
    HIDDEN.replace_all(text, "").into_owned()
}

const SUMMARY_WIDTH: usize = 80;

fn script_summary(script: &str) -> String {
    if let Some(description) = crate::workflow_metadata::parse(script).ok()
        .and_then(|meta| meta.get("description").and_then(Value::as_str).map(str::to_string))
    {
        return plain(&description);
    }
    let first = script.split('\n').find(|line| !line.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| utf16_prefix(script, 40));
    let first = plain(&first);
    let shown = if bun_width::width(first.as_str()) > SUMMARY_WIDTH || first.encode_utf16().count() > SUMMARY_WIDTH {
        format!("{}\u{2026}", utf16_prefix(&first, SUMMARY_WIDTH - 1))
    } else {
        first
    };
    let more = script.matches('\n').count();
    match more {
        0 => shown,
        1 => format!("{shown} \u{2026} +1 line"),
        _ => format!("{shown} \u{2026} +{more} lines"),
    }
}

fn utf16_prefix(text: &str, units: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for grapheme in bun_width::graphemes::graphemes(text) {
        let size = grapheme.encode_utf16().count();
        if used + size > units {
            break;
        }
        used += size;
        out.push_str(grapheme);
    }
    out
}

pub(super) fn tool_header(input: &Value) -> String {
    let script = input.get("script").and_then(Value::as_str);
    let lead = if let Some(path) = input.get("scriptPath").and_then(Value::as_str) {
        let path = plain(path);
        std::path::Path::new(&path).file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or(path)
    } else if let Some(name) = input.get("name").and_then(Value::as_str) {
        format!("dynamic workflow: {}", plain(name))
    } else {
        return script.map(script_summary).unwrap_or_default();
    };
    match script {
        Some(script) => format!("{lead} \u{b7} {}", script_summary(script)),
        None => lead,
    }
}

pub(super) fn pending_workflows(rt: &Runtime) -> usize {
    static TASK_ID: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"<task-id>([^<]+)</task-id>").expect("task id pattern"));
    let mut ids: Vec<String> = rt.running_tasks().into_iter().filter(|task| task.task_type == "local_workflow").map(|task| task.task_id).collect();
    for text in rt.waiting_notification_texts() {
        if !text.contains("<task-notification>") || text.contains("<status>killed</status>") {
            continue;
        }
        for found in TASK_ID.captures_iter(&text) {
            let id = &found[1];
            if !ids.iter().any(|known| known == id) && crate::workflow::is_workflow_task(rt, id) {
                ids.push(id.to_string());
            }
        }
    }
    ids.len()
}

fn running_spans((size, is_default): (&str, bool), theme: &Theme) -> Vec<Span<'static>> {
    let pointer = Style::default().fg(theme.suggestion);
    let mut spans = vec![
        Span::raw("Running in background \u{b7} "),
        Span::styled("/workflows", pointer),
        Span::raw(" to monitor and save"),
    ];
    if is_default && size != "unrestricted" {
        spans.push(Span::raw(format!(" \u{b7} {size} size (")));
        spans.push(Span::styled("/config", pointer));
        spans.push(Span::raw(")"));
    }
    spans
}

impl Workflows {
    fn ended_result_row(&self, rt: &Runtime, result: Option<&Value>, theme: &Theme) -> Option<Vec<Span<'static>>> {
        let task_id = result?.get("taskId").and_then(Value::as_str)?;
        let entry = self.entries.iter().find(|entry| entry.task_id == task_id)?;
        if !matches!(entry.status.as_str(), "completed" | "failed" | "killed") {
            return None;
        }
        let session = self.session.clone().or_else(|| rt.current_conversation_id().ok());
        let (agents, tokens) = entry.with_rows(rt, session.as_deref(), |rows| {
            if rows.agents.is_empty() { (entry.agent_count, entry.total_tokens) } else { (rows.agents.len(), rows.usage().0) }
        });
        let duration = (entry.start_time > 0 && entry.duration_ms > 0).then_some(entry.duration_ms);
        Some(ended_spans(&entry.status, duration, agents, tokens, theme))
    }
}

fn ended_spans(status: &str, duration: Option<u64>, agents: usize, tokens: u64, theme: &Theme) -> Vec<Span<'static>> {
    let (icon, colour, spoken, verb) = match status {
        "failed" => ("\u{2718}", theme.error, "failed:", "Failed"),
        "killed" => ("\u{2718}", theme.error, "failed:", "Stopped"),
        _ => ("\u{2714}", theme.success, "done:", "Completed"),
    };
    let mut spans = vec![
        Span::styled(icon, Style::default().fg(colour).patch(crate::terminal_io::screen_reader::spoken(spoken))),
        Span::styled(" ", Style::default().fg(colour)),
        Span::raw(verb),
    ];
    if let Some(ms) = duration {
        spans.push(Span::raw(format!(" in {}", super::bash_footer::duration_text(ms, false))));
    }
    if agents > 0 {
        spans.push(Span::raw(format!(" \u{b7} {agents} {}", if agents == 1 { "agent" } else { "agents" })));
    }
    if tokens > 0 {
        spans.push(Span::raw(format!(" \u{b7} {} tokens", crate::model::unknown::window_label(tokens))));
    }
    spans
}

pub(super) fn age(ms: u64) -> String {
    let seconds = ms / 1000;
    if seconds < 60 {
        return format!("{seconds}s");
    }
    let minutes = seconds / 60;
    if minutes < 60 {
        return format!("{minutes}m{:02}s", seconds % 60);
    }
    let hours = minutes / 60;
    if hours < 24 {
        return format!("{hours}h{:02}m", minutes % 60);
    }
    format!("{}d{:02}h", hours / 24, hours % 24)
}

fn header(entry: &Workflow, rows: &progress::Rows, paused: Option<crate::workflow::limit_wait::Status>, now: u64) -> (String, String) {
    let ended = match entry.status.as_str() {
        "completed" => " \u{b7} done",
        "killed" => " \u{b7} stopped",
        "paused" => " \u{b7} paused",
        "failed" => " \u{b7} failed",
        _ => "",
    };
    let subtext = match paused.filter(|_| entry.status == "running") {
        Some(wait) => super::agents_panel::paused_line(crate::usage_limits::when(wait.resets_at, false, true, false).as_deref(), wait.held_for_login),
        None => entry.description.clone(),
    };
    let (done, total) = progress::Rows::agent_totals(&rows.phase_views(), entry.agent_count.max(rows.agents.len()));
    let elapsed = if is_running(&entry.status) { now.saturating_sub(entry.start_time) } else { entry.duration_ms };
    let stats = format!("{done}/{total} {} \u{b7} {}{ended}", if total == 1 { "agent" } else { "agents" }, age(elapsed));
    (subtext, stats)
}

#[cfg(test)]
mod tests {
    use super::{result_row, tool_header, Workflows};
    use serde_json::{json, Value};

    #[test]
    fn a_running_workflow_row_names_the_default_size_and_where_to_change_it() {
        let theme = crate::tui::markdown::Theme::default();
        let text = |size| super::running_spans(size, &theme).iter().map(|span| span.content.to_string()).collect::<String>();
        assert_eq!(text(("medium", true)), "Running in background \u{b7} /workflows to monitor and save \u{b7} medium size (/config)");
        assert_eq!(text(("small", true)), "Running in background \u{b7} /workflows to monitor and save \u{b7} small size (/config)");
        assert_eq!(text(("large", false)), "Running in background \u{b7} /workflows to monitor and save");
        assert_eq!(text(("unrestricted", true)), "Running in background \u{b7} /workflows to monitor and save");
        let spans = super::running_spans(("medium", true), &theme);
        assert_eq!(spans.iter().find(|span| span.content == "/config").and_then(|span| span.style.fg), Some(theme.suggestion));
    }

    #[test]
    fn completion_identity_uses_structured_type_and_run_id() {
        let mut workflows = Workflows::default();
        workflows.observe(&json!({"subtype":"task_updated","task_id":"w12345678",
            "run_id":"wf_12345678","patch":{"status":"completed"}}));
        workflows.observe(&json!({"subtype":"task_started","task_id":"w12345678",
            "run_id":"wf_12345678","task_type":"local_workflow",
            "workflow_name":"Example","description":"Example description"}));
        assert_eq!(workflows.entries.len(), 1);
        assert_eq!(workflows.entries[0].status, "completed");
        assert_eq!(workflows.entries[0].name.as_deref(), Some("Example"));

        workflows.observe(&json!({"subtype":"task_notification","task_id":"w87654321",
            "task_type":"local_workflow","status":"failed"}));
        assert_eq!(workflows.entries.len(), 2);
        let failed = workflows.entries.iter().find(|entry| entry.task_id == "w87654321").unwrap();
        assert_eq!(failed.status, "failed");
    }

    #[test]
    fn p_resumes_stopped_and_failed_runs_from_the_list_and_detail_but_not_completed_runs() {
        use super::{Action, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, View};

        let mut rt = crate::tools::Runtime::for_test(&std::env::temp_dir());
        rt.owner_session_id = uuid::Uuid::new_v4().to_string();
        rt.api.replace_session_id(&rt.owner_session_id).unwrap();
        let theme = crate::tui::markdown::Theme::default();
        for status in ["stopped", "failed", "completed"] {
            let mut workflows = Workflows::default();
            workflows.prepare_session(&rt);
            workflows.observe(&json!({"subtype":"task_started","task_id":"w12345678",
                "run_id":"wf_12345678","task_type":"local_workflow","description":"Scan"}));
            workflows.observe(&json!({"subtype":"task_updated","task_id":"w12345678",
                "run_id":"wf_12345678","patch":{"status":if status == "stopped" { "killed" } else { status }}}));
            workflows.observe(&json!({"subtype":"task_notification","task_id":"w12345678",
                "run_id":"wf_12345678","status":status}));
            workflows.merge_history(vec![super::history::Snapshot {
                run_id: "wf_12345678".into(), task_id: "w00000001".into(), workflow_name: None,
                summary: "Previous attempt".into(), status: "killed".into(), start_time: 1,
                duration_ms: 100, agent_count: 0, total_tokens: 0, progress: Default::default(), script: None,
            }]);
            crate::workflow::with_ended_panel_run(&rt, "wf_12345678", "w12345678", status, || {
                for view in [View::List, View::Detail] {
                    workflows.show(view, 0);
                    let lines = workflows.lines(&rt, 120, 34, &theme, false);
                    let footer = lines.last().unwrap().to_string();
                    assert_eq!(footer.contains("p to resume"), status != "completed", "{footer}");
                    if status == "stopped" && workflows.view == View::Detail {
                        assert!(lines.iter().any(|line| line.to_string().contains(" · stopped")));
                    }
                    let p = KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE);
                    assert!(workflows.handle_key(KeyEvent { kind: KeyEventKind::Repeat, ..p }, &rt).is_none());
                    assert!(workflows.open);
                    let action = workflows.handle_key(p, &rt);
                    if status == "completed" {
                        assert!(action.is_none() && workflows.open);
                    } else {
                        let Some(Action::Resume(prompt)) = action else { panic!("expected to resume {status} workflow") };
                        assert!(prompt.starts_with(&format!("Resume the {status} workflow by calling: ")));
                        assert!(prompt.contains("resumeFromRunId: 'wf_12345678'"));
                        assert!(!workflows.open);
                    }
                }
            });
        }
    }

    #[test]
    fn completion_summary_is_only_an_identity_hint() {
        let mut workflows = Workflows::default();
        for (id, summary) in [
            ("w12345678", "Dynamic workflow \"one\" failed: secret report"),
            ("w87654321", "Workflow \"two\" completed"),
        ] {
            workflows.observe(&json!({"subtype":"task_notification","task_id":id,
                "status":"completed","summary":summary}));
        }
        assert_eq!(workflows.entries.len(), 2);
        assert!(workflows.entries.iter().all(|entry| entry.description == "Dynamic workflow"));
        workflows.observe(&json!({"subtype":"task_notification","task_id":"wabcdef12",
            "run_id":"wf_12345678","task_type":"local_bash","status":"completed"}));
        assert_eq!(workflows.entries.len(), 2);
    }

    #[test]
    fn live_resume_supersedes_history_and_ignores_its_old_completion() {
        use super::history::Snapshot;

        let mut workflows = Workflows::default();
        let old = Snapshot {
            run_id: "wf_reused1".into(), task_id: "w11111111".into(), workflow_name: Some("first-attempt".into()),
            summary: "First attempt".into(), status: "paused".into(),
            start_time: 1, duration_ms: 2000, agent_count: 1, total_tokens: 30,
            progress: Default::default(),
            script: None,
        };
        workflows.merge_history(vec![old]);
        workflows.observe(&json!({"subtype":"task_started","task_id":"w22222222",
            "run_id":"wf_reused1","task_type":"local_workflow","workflow_name":"resumed","description":"Finishing run"}));
        workflows.observe(&json!({"subtype":"task_notification","task_id":"w11111111",
            "run_id":"wf_reused1","task_type":"local_workflow","status":"completed"}));
        let rows: Vec<_> = workflows.entries.iter().map(|run| (run.name.as_deref(), run.status.as_str())).collect();
        assert_eq!(rows, [(Some("resumed"), "running")]);
    }

    #[test]
    fn new_runs_do_not_change_the_open_detail_target() {
        use super::{history::Snapshot, Focus, View};

        let snapshot = |run_id: &str, task_id: &str, start_time| Snapshot {
            run_id: run_id.into(), task_id: task_id.into(), workflow_name: None, summary: run_id.into(),
            status: "paused".into(), start_time, duration_ms: 93, agent_count: 0, total_tokens: 0,
            progress: Default::default(),
            script: None,
        };
        let mut workflows = Workflows::default();
        workflows.merge_history(vec![
            snapshot("wf_other000", "w11111111", 9),
            snapshot("wf_selected", "w22222222", 4),
        ]);
        workflows.open = true;
        workflows.selected = 1;
        workflows.view = View::DetailFromList;
        workflows.detail.focus = Focus::Card;
        workflows.observe(&json!({"subtype":"task_started","task_type":"local_workflow","run_id":"wf_new0000","task_id":"w33333333"}));
        assert_eq!(workflows.entries.iter().map(|entry| entry.task_id.as_str()).collect::<Vec<_>>(),
            ["w33333333", "w11111111", "w22222222"]);
        assert_eq!(workflows.entries[workflows.selected].task_id, "w22222222");
        assert!(workflows.detail.focus == Focus::Card);

        workflows.observe(&json!({"subtype":"task_started","task_type":"local_workflow","run_id":"wf_selected","task_id":"w44444444"}));
        workflows.observe(&json!({"subtype":"task_notification","task_type":"local_workflow","run_id":"wf_selected","task_id":"w22222222","status":"failed"}));
        let current = &workflows.entries[workflows.selected];
        assert_eq!((current.run_id.as_str(), current.task_id.as_str(), current.status.as_str()),
            ("wf_selected", "w44444444", "running"));
        assert!(workflows.detail.focus == Focus::Phases);
    }

    fn panes_text(detail: &super::Detail, rows: &super::progress::Rows, width: usize, room: usize) -> String {
        let theme = crate::tui::markdown::Theme::default();
        let mut lines = Vec::new();
        detail.panes(&mut lines, rows, width, room, true, &theme);
        lines.iter().map(|line| line.to_string().trim_end().to_string()).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn phase_filter_and_card_report_the_selected_agent() {
        use super::{progress, Detail, KeyCode};
        let agent = |label: &str, state: &str, tokens: u64| json!({
            "label":label, "state":state, "phaseIndex":1, "queuedAt":0, "startedAt":100,
            "lastProgressAt":900, "tokens":tokens, "toolCalls":2, "cached":false
        });
        let rows: progress::Rows = serde_json::from_value(json!({
            "phases":["Collect","Review"], "planned":2,
            "agents":{"1":agent("Read notes", "done", 20),"2":agent("Check edits", "error", 7)}
        })).unwrap();
        let mut detail = Detail::default();
        for key in [KeyCode::Down, KeyCode::Right, KeyCode::Char('f'), KeyCode::Char('f'), KeyCode::Enter, KeyCode::Enter] {
            detail.handle(key, &rows);
        }
        for width in [48, 76] {
            let text = panes_text(&detail, &rows, width, 30);
            assert!(text.contains("Check edits · failed") && text.contains("Agent failed."), "{text}");
            assert!(text.contains("2 tool calls · 7 tokens") && text.contains("100 ms queued · 800 ms active"), "{text}");
            assert!(!text.contains("Read notes"), "{text}");
        }
        assert!(detail.back());
        assert!(detail.back());
        detail.handle(KeyCode::Enter, &rows);
        let text = panes_text(&detail, &rows, 76, 30);
        assert!(text.contains("Review · 2 agents") && text.contains("\u{2714} Read notes") && text.lines().any(|line| line.contains("\u{276f}\u{2718} Check edits")), "{text}");
    }

    #[test]
    fn filtered_selection_tracks_the_agent_when_an_earlier_call_settles() {
        use super::{progress, Detail, KeyCode};
        let agent = |label: &str| json!({"label": label, "state":"running", "phaseIndex":0,
            "queuedAt":0, "startedAt":1, "lastProgressAt":1, "tokens":0, "toolCalls":0, "cached":false});
        let mut rows: progress::Rows = serde_json::from_value(json!({
            "phases":["Review"], "planned":1, "agents":{"0":agent("Read"),"1":agent("Check"),"2":agent("Summarize"),"3":agent("Publish")}
        })).unwrap();
        let mut detail = Detail::default();
        for key in [KeyCode::Enter, KeyCode::Char('f'), KeyCode::Down] { detail.handle(key, &rows); }
        rows.agents.get_mut(&0).unwrap().state = progress::State::Done;
        for width in [48, 76] {
            let text = panes_text(&detail, &rows, width, 30);
            assert!(text.lines().any(|line| line.contains('\u{276f}') && line.contains("Check")), "{text}");
            assert!(text.contains("showing 3 running"), "{text}");
        }
        detail.handle(KeyCode::Enter, &rows);
        rows.agents.get_mut(&1).unwrap().state = progress::State::Done;
        assert!(panes_text(&detail, &rows, 48, 30).contains("Check · done"));
        detail.handle(KeyCode::Down, &rows);
        assert!(panes_text(&detail, &rows, 48, 30).contains("Summarize · running"));
    }

    #[test]
    fn stacked_agent_view_scrolls_with_the_space_left_after_phases() {
        use super::{progress, Detail, KeyCode};

        let agents: serde_json::Map<String, serde_json::Value> = (0..12).map(|index| {
            (index.to_string(), json!({"label": format!("Review {index:02}"), "phaseIndex": 0,
                "state":"done", "queuedAt":0, "lastProgressAt":1, "tokens":0, "toolCalls":0, "cached":false}))
        }).collect();
        let rows: progress::Rows = serde_json::from_value(json!({"phases":["Read","Check","Summarize"], "planned":3, "agents":agents})).unwrap();
        let mut detail = Detail::default();
        let tight = panes_text(&detail, &rows, 44, 12);
        assert!(tight.lines().next().unwrap().contains("\u{276f} \u{2714} Read"), "{tight}");
        assert!(tight.contains("Read · 12 agents"), "{tight}");

        detail.handle(KeyCode::Enter, &rows);
        for _ in 0..11 {
            detail.handle(KeyCode::Down, &rows);
        }
        for room in [12, 20] {
            let text = panes_text(&detail, &rows, 44, room);
            assert!(text.contains("\u{276f} \u{2714} Review 11"), "{text}");
            assert!(!text.contains("Review 00"), "{text}");
            assert!(text.contains("of 12 "), "the box says where its window sits: {text}");
        }
    }

    #[test]
    fn the_detail_draws_the_reference_boxes_at_both_widths() {
        use super::{Workflow, View};
        let cwd = std::env::temp_dir().join(format!("wf-boxes-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let rt = crate::tools::Runtime::for_test(&cwd);
        let theme = crate::tui::markdown::Theme::default();
        let agent = |label: &str, state: &str| json!({"label":label, "state":state, "queuedAt":1, "startedAt":1, "lastProgressAt":1, "tokens":11, "toolCalls":0, "cached":false});
        let progress = serde_json::from_value(json!({"phases":["First","Second"], "planned":2,
            "agents":{"0":agent("one","done"),"1":agent("two","running")}})).unwrap();
        let mut workflows = Workflows::default();
        workflows.entries.push(Workflow {
            task_id: "w00000001".into(), run_id: "wf_000001".into(), description: "Pausable run".into(), name: Some("pausable".into()),
            status: "running".into(), start_time: super::now_ms(), duration_ms: 0, agent_count: 0, total_tokens: 0, progress, script: None,
        });
        workflows.open = true;
        workflows.view = View::Detail;
        let text = |workflows: &mut Workflows, columns: u16, rows: u16| workflows.lines(&rt, columns, rows, &theme, true).iter()
            .map(|line| line.to_string().trim_end().to_string()).collect::<Vec<_>>();

        let wide = text(&mut workflows, 100, 34);
        assert_eq!(wide.len(), 31, "{wide:#?}");
        assert_eq!(wide[0], "\u{2594}".repeat(100));
        assert_eq!(wide[1], "  pausable");
        assert!(wide[2].starts_with("  Pausable run") && wide[2].ends_with("0/2 agents \u{b7} 0s") && wide[2].chars().count() == 98, "{}", wide[2]);
        assert_eq!(wide[3], "");
        assert_eq!(wide[4], format!("  \u{256d} Phases {}\u{252c} First \u{b7} 0 agents {}\u{256e}", "\u{2500}".repeat(8), "\u{2500}".repeat(59)));
        assert_eq!(wide[5], format!("  \u{2502} \u{276f} 1 First      \u{2502} Not started yet{}\u{2502}", " ".repeat(61)));
        assert_eq!(wide[6], format!("  \u{2502}   2 Second     \u{2502}{}\u{2502}", " ".repeat(77)));
        assert_eq!(wide[27], format!("  \u{2502}{}\u{2502}{}\u{2502}", " ".repeat(16), " ".repeat(77)));
        assert_eq!(wide[28], format!("  \u{2570}{}\u{2534}{}\u{256f}", "\u{2500}".repeat(16), "\u{2500}".repeat(77)));
        assert_eq!(wide[29], "");
        assert_eq!(wide[30], "  \u{2191}/\u{2193} to navigate \u{b7} x to stop workflow \u{b7} p to pause \u{b7} enter to view \u{b7} esc to close");

        let narrow = text(&mut workflows, 52, 30);
        assert_eq!(narrow.len(), 27, "{narrow:#?}");
        assert_eq!(narrow[4], "  \u{276f} 1 First");
        assert_eq!(narrow[5], "    2 Second");
        assert_eq!(narrow[6], format!("  \u{256d}{}\u{256e}", "\u{2500}".repeat(46)));
        assert_eq!(narrow[7], format!("  \u{2502} First{}\u{2502}", " ".repeat(40)));
        assert_eq!(narrow[8], format!("  \u{2502} 0 agents{}\u{2502}", " ".repeat(37)));
        assert_eq!(narrow[10], format!("  \u{2502} Not started yet{}\u{2502}", " ".repeat(30)));
        assert_eq!(narrow[24], format!("  \u{2570}{}\u{256f}", "\u{2500}".repeat(46)));
        assert_eq!(narrow[26], "  x to stop workflow \u{b7} p to pause \u{b7} esc to close");
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn a_narrow_run_row_keeps_its_name_and_time_and_drops_the_counts() {
        use super::{list_item, option_list, progress, Workflow};
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;
        use ratatui::widgets::{Paragraph, Widget};
        let theme = crate::tui::markdown::Theme::default();
        let rows: progress::Rows = serde_json::from_value(json!({"phases": [], "agents": {}})).unwrap();
        let entry = Workflow {
            task_id: "t1".into(),
            run_id: "r1".into(),
            description: "Audit".into(),
            name: Some("nightly-audit".into()),
            status: "completed".into(),
            start_time: 0,
            duration_ms: 125_000,
            agent_count: 3,
            total_tokens: 48_200,
            progress: serde_json::from_value(json!({"phases": [], "agents": {}})).unwrap(),
            script: None,
        };
        let item = list_item(&entry, &rows, 0, &theme);
        let time = crate::tui::bash_footer::duration_text(125_000, false);
        let list = vec![option_list::Row::Item(item)];
        let screen = |width: u16| {
            let lines: Vec<_> = option_list::render(&list, 0, false, 5, width as usize, &theme, Default::default(), &option_list::Scroll::default());
            let area = Rect::new(0, 0, width, 1);
            let mut buffer = Buffer::empty(area);
            Paragraph::new(lines).render(area, &mut buffer);
            (0..width).map(|x| buffer[(x, 0)].symbol().to_string()).collect::<String>().trim_end().to_string()
        };
        let wide = screen(80);
        assert!(wide.starts_with("\u{276f} \u{2714} nightly-audit   "), "{wide}");
        assert!(wide.ends_with(&format!("{time} \u{b7} 3 agents \u{b7} {} tokens", crate::model::unknown::window_label(48_200))), "{wide}");
        let narrow = screen(30);
        assert_eq!(narrow, format!("\u{276f} \u{2714} nightly-audit   {time}"));
    }

    #[test]
    fn the_detail_header_shows_a_usage_limit_pause() {
        use super::{header, progress, Workflow};
        use crate::workflow::limit_wait::Status;
        let rows: progress::Rows = serde_json::from_value(json!({"phases": [], "agents": {}})).unwrap();
        let mut entry = Workflow {
            task_id: "t1".into(),
            run_id: "r1".into(),
            description: "Audit the notes".into(),
            name: Some("nightly-audit".into()),
            status: "running".into(),
            start_time: 1_000,
            duration_ms: 0,
            agent_count: 3,
            total_tokens: 0,
            progress: serde_json::from_value(json!({"phases": [], "agents": {}})).unwrap(),
            script: None,
        };
        let held = Status { resets_at: 0.0, resume_at_ms: 0.0, waiting_agents: 2, held_for_login: true };
        assert_eq!(header(&entry, &rows, Some(held), 66_000), (
            "Paused \u{b7} login changed \u{b7} send a prompt to continue".to_string(),
            "0/3 agents \u{b7} 1m05s".to_string(),
        ));
        let waiting = Status { held_for_login: false, ..held };
        assert_eq!(header(&entry, &rows, Some(waiting), 66_000).0, "Paused \u{b7} usage limit");
        assert_eq!(header(&entry, &rows, None, 66_000).0, "Audit the notes");
        entry.status = "completed".into();
        entry.duration_ms = 2 * 3_600_000 + 5 * 60_000;
        assert_eq!(header(&entry, &rows, Some(waiting), 0), ("Audit the notes".to_string(), "0/3 agents \u{b7} 2h05m \u{b7} done".to_string()));
    }

    #[test]
    fn the_run_list_takes_half_the_terminal_and_keeps_its_title() {
        use super::history::Snapshot;
        let cwd = std::env::temp_dir().join(format!("wf-list-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let rt = crate::tools::Runtime::for_test(&cwd);
        let theme = crate::tui::markdown::Theme::default();
        let mut workflows = Workflows::default();
        workflows.merge_history((0..40).map(|at| Snapshot {
            run_id: format!("wf_{at:08}"), task_id: format!("w{at:08}"), workflow_name: Some(format!("run-{at}")),
            summary: format!("run {at}"), status: "completed".into(), start_time: at, duration_ms: 1000, agent_count: 0, total_tokens: 0,
            progress: Default::default(),
            script: None,
        }).collect());
        for (height, list) in [(40usize, 20usize), (24, 12)] {
            let lines = workflows.list_lines(&rt, 80, height, &theme, false);
            let text: Vec<String> = lines.iter().map(|line| line.to_string()).collect();
            assert_eq!(text[1].trim(), "Dynamic workflows", "{height} rows");
            let shown = text.iter().filter(|line| line.contains("run-")).count();
            assert!(shown <= list && shown > 0, "{height} rows show {shown}");
            assert!(lines.len() < height, "{height} rows: the dialog leaves the prompt room");
        }
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn an_ended_workflow_row_says_how_it_ended_with_its_time_agents_and_tokens() {
        use super::history::Snapshot;
        let cwd = std::env::temp_dir().join(format!("wf-ended-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let rt = crate::tools::Runtime::for_test(&cwd);
        let theme = crate::tui::markdown::Theme::default();
        let mut workflows = Workflows::default();
        let snapshot = |at: u64, status: &str, duration_ms: u64, agent_count: usize, total_tokens: u64| Snapshot {
            run_id: format!("wf_{at:08}"), task_id: format!("w{at:08}"), workflow_name: None,
            summary: format!("run {at}"), status: status.into(), start_time: 1_000 + at, duration_ms, agent_count, total_tokens,
            progress: Default::default(),
            script: None,
        };
        workflows.merge_history(vec![
            snapshot(1, "completed", 62_000, 3, 12_400),
            snapshot(2, "failed", 5_000, 1, 0),
            snapshot(3, "killed", 0, 0, 0),
            snapshot(4, "running", 0, 2, 10),
        ]);
        let row = |task: &str| {
            workflows.ended_result_row(&rt, Some(&json!({"taskId": task})), &theme)
                .map(|spans| spans.iter().map(|span| span.content.to_string()).collect::<String>())
        };
        assert_eq!(row("w00000001").as_deref(), Some("\u{2714} Completed in 1m 2s \u{b7} 3 agents \u{b7} 12.4k tokens"));
        assert_eq!(row("w00000002").as_deref(), Some("\u{2718} Failed in 5s \u{b7} 1 agent"));
        assert_eq!(row("w00000003").as_deref(), Some("\u{2718} Stopped"));
        assert_eq!(row("w00000004"), None, "a running run keeps the running row");
        assert_eq!(row("w99999999"), None);
        let spans = workflows.ended_result_row(&rt, Some(&json!({"taskId": "w00000002"})), &theme).unwrap();
        assert_eq!(spans[0].style.fg, Some(theme.error));
        let spans = workflows.ended_result_row(&rt, Some(&json!({"taskId": "w00000001"})), &theme).unwrap();
        assert_eq!(spans[0].style.fg, Some(theme.success));
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn the_workflow_header_names_the_run_not_its_input() {
        let script = "export const meta = { name: 'pausable', description: 'Pausable run', phases: [{ title: 'First' }] }\nawait agent('one')\n";
        assert_eq!(tool_header(&json!({"script": script})), "Pausable run");
        assert_eq!(tool_header(&json!({"scriptPath": "/tmp/s/workflows/scripts/pausable-wf_abc123.js", "resumeFromRunId": "wf_abc123"})), "pausable-wf_abc123.js");
        assert_eq!(tool_header(&json!({"name": "review"})), "dynamic workflow: review");
        assert_eq!(tool_header(&json!({"scriptPath": "/x/a.js", "script": script})), "a.js \u{b7} Pausable run");
        assert_eq!(tool_header(&json!({"script": "\n  const a = 1\nreturn a\n"})), "  const a = 1 \u{2026} +3 lines");
        let long = format!("// {}\nx", "y".repeat(100));
        assert_eq!(tool_header(&json!({"script": long})), format!("// {}\u{2026} \u{2026} +1 line", "y".repeat(76)));
        assert_eq!(tool_header(&json!({})), "");
    }

    #[test]
    fn a_workflow_row_without_its_task_points_at_the_workflows_dialog() {
        let cwd = std::env::temp_dir().join(format!("wf-row-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let rt = crate::tools::Runtime::for_test(&cwd);
        let theme = crate::tui::markdown::Theme::default();
        let workflows = Workflows::default();
        let text = |result: Option<&Value>| result_row(&workflows, &rt, result, &cwd, &theme).iter().map(|span| span.content.to_string()).collect::<String>();
        assert_eq!(text(Some(&json!({"status": "async_launched", "taskId": "w0000000a"}))), "/workflows to view dynamic workflow runs");
        assert_eq!(text(None), "/workflows to view dynamic workflow runs");
        let _ = std::fs::remove_dir_all(&cwd);
    }
}
