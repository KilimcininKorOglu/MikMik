use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::markdown::Theme;
use super::{notifications, truncate_width, App, UiItem};
use crate::keybindings as kb;
use crate::teams::protocol;
use crate::teams::runtime::{self, View};

const IDLE_ROWS: usize = 3;
const NOTICE: Duration = Duration::from_millis(5000);
const PLACEHOLDER_NAME: usize = 20;
const COMMAND_NOTICE: &str = "agent-view-command-notice";

struct Held {
    index: usize,
    since: Instant,
    verb: &'static str,
}

#[derive(Default)]
pub(super) struct State {
    focus: Option<usize>,
    viewing: Option<String>,
    viewing_agent: Option<(String, String)>,
    recorded: Option<(String, Vec<crate::api::Message>, String)>,
    spawned_seen: usize,
    held: Option<Held>,
    stash: Option<super::items::Items>,
    echoes: Vec<String>,
    pub(super) agents: super::agent_rows::AgentRows,
    pub(super) workflows: super::workflow_rows::WorkflowRows,
    workflow_caps: Option<(Instant, Option<super::workflow_rows::Caps>)>,
    command_confirm: Option<CommandConfirm>,
    confirmed: Option<(String, String)>,
    idle_expanded: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum LeaderCommand {
    Block(String),
    Confirm { title: String, yes: String },
}

pub(super) struct CommandConfirm {
    input: String,
    task_id: String,
    title: String,
    yes_label: String,
    yes: bool,
}

fn leader_command(name: &str, invoked_as: &str, teammate: bool, has_own_effort: bool) -> Option<LeaderCommand> {
    let what = if teammate { "teammate" } else { "agent" };
    match name {
        "model" | "fast" | "effort" => {
            if name == "effort" && !has_own_effort {
                return None;
            }
            let whose = if teammate { "the team lead" } else { "the main conversation" };
            let setting = if name == "fast" { "fast mode" } else { name };
            Some(LeaderCommand::Block(format!("/{invoked_as} changes {whose}'s {setting}, not this {what}'s")))
        }
        "compact" | "clear" | "rewind" => {
            let whose = if teammate { "the team lead's conversation" } else { "the main conversation" };
            Some(LeaderCommand::Confirm {
                title: format!("/{invoked_as} acts on {whose}, not this {what}"),
                yes: format!("Run /{invoked_as} on {whose}"),
            })
        }
        _ => None,
    }
}

fn viewed_task(app: &App) -> Option<(String, bool)> {
    if let Some((task_id, _)) = &app.teams.viewing_agent {
        return Some((task_id.clone(), false));
    }
    let name = app.teams.viewing.as_deref()?;
    runtime::views().into_iter().find(|view| view.name == name).map(|view| (view.task_id, true))
}

impl State {
    fn hold(&mut self, text: &str, task_id: String, teammate: bool) -> (Option<String>, bool) {
        let confirmed = self.confirmed.take();
        let Some(rest) = text.trim_start().strip_prefix('/') else { return (None, false) };
        let invoked = rest.split_whitespace().next().unwrap_or_default();
        let Some(command) = crate::commands::SLASH_COMMANDS.iter().find(|cmd| {
            (cmd.name.trim_start_matches('/') == invoked || cmd.aliases.iter().any(|alias| *alias == invoked))
                && crate::commands::command_is_enabled(cmd.name)
        }) else {
            return (None, false);
        };
        match leader_command(command.name.trim_start_matches('/'), invoked, teammate, false) {
            None => (None, false),
            Some(LeaderCommand::Block(notice)) => (Some(notice), true),
            Some(LeaderCommand::Confirm { .. }) if confirmed.is_some_and(|(input, id)| input == text && id == task_id) => (None, false),
            Some(LeaderCommand::Confirm { title, yes }) => {
                if self.command_confirm.is_none() {
                    self.command_confirm = Some(CommandConfirm { input: text.to_string(), task_id, title, yes_label: yes, yes: false });
                }
                (None, true)
            }
        }
    }

    fn confirm_key(&mut self, key: &KeyEvent) -> bool {
        let Some(confirm) = self.command_confirm.as_mut() else { return false };
        match super::risky_confirm::key(&mut confirm.yes, key) {
            super::risky_confirm::Answer::Stay => false,
            super::risky_confirm::Answer::No => {
                self.command_confirm = None;
                false
            }
            super::risky_confirm::Answer::Yes => {
                let confirm = self.command_confirm.take().expect("open question");
                self.confirmed = Some((confirm.input, confirm.task_id));
                true
            }
        }
    }
}

pub(super) fn hold_leader_command(app: &mut App, text: &str) -> bool {
    let Some((task_id, teammate)) = viewed_task(app) else {
        app.teams.confirmed = None;
        return false;
    };
    let (notice, held) = app.teams.hold(text, task_id, teammate);
    if let Some(notice) = notice {
        let segment = notifications::Segment { text: notice, tone: None, dim: false, bold: false };
        let mut note = notifications::Notification::segments(COMMAND_NOTICE, vec![segment], notifications::Priority::Immediate);
        note.fold = true;
        app.notifications.add(note, Instant::now());
    }
    held
}

pub(super) fn confirm_open(app: &App) -> bool {
    app.teams.command_confirm.is_some()
}

pub(super) fn confirm_key(app: &mut App, key: &KeyEvent) -> bool {
    app.teams.confirm_key(key)
}

pub(super) fn confirm_lines(app: &App, width: usize) -> Option<Vec<Line<'static>>> {
    let confirm = app.teams.command_confirm.as_ref()?;
    let theme = &app.theme;
    let dim = theme.dim_style();
    let mut out = super::misc_panels::head(width, &confirm.title, theme.warning);
    out.push(Line::default());
    let highlight = Style::default().fg(theme.suggestion);
    for (yes, label) in [(true, confirm.yes_label.as_str()), (false, "No, cancel")] {
        let focused = yes == confirm.yes;
        out.push(Line::from(vec![
            Span::raw("  "),
            if focused { Span::styled("\u{276f} ", highlight) } else { Span::raw("  ") },
            Span::styled(label.to_string(), if focused { highlight } else { Style::default() }),
        ]));
    }
    out.push(Line::default());
    let inner = width.saturating_sub(4).max(1);
    let hint = super::hints::dialog_row(&[super::hints::list_select(2)], Vec::new(), None, None, Some(inner));
    out.push(Line::from(vec![Span::raw("  "), Span::styled(hint, dim)]));
    Some(out)
}

fn drop_command_state(app: &mut App) {
    app.teams.command_confirm = None;
    app.teams.confirmed = None;
    app.notifications.remove(COMMAND_NOTICE, Instant::now());
}

fn on() -> bool {
    crate::teams::enabled()
}

pub(super) fn present() -> bool {
    on() && runtime::alive() > 0
}

fn truecolor() -> bool {
    !crate::bg_rv::background_session()
        && crate::daemon_client::claude_color_level(std::io::IsTerminal::is_terminal(&std::io::stdout())) >= 3
}

fn rgb(r: u8, g: u8, b: u8) -> Color {
    if truecolor() { Color::Rgb(r, g, b) } else { super::markdown::color(r, g, b) }
}

fn selected_color() -> Color {
    rgb(153, 204, 255)
}

fn member_color(name: Option<&str>, theme: &Theme) -> Option<Color> {
    name.and_then(|name| theme.agent_color(name))
}

enum Target {
    Main,
    Teammate(View),
    Agent(String),
    Workflow(String),
    IdleFold,
}

struct Row {
    name: Option<String>,
    description: String,
    right: String,
    folded: bool,
    agent: Option<(String, Option<super::agent_rows::Ended>)>,
}

fn seconds_text(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    if seconds >= 60 {
        format!("{}m {}s", seconds / 60, seconds % 60)
    } else {
        format!("{seconds}s")
    }
}

fn tree(app: &App) -> bool {
    present() || !app.teams.agents.listed().is_empty()
}

fn show_workflows(app: &App) -> bool {
    !app.shell.is_bash() && !app.slash_menu_active() && !app.at_menu.is_open()
}

fn workflow_rows(app: &App) -> &[super::workflow_rows::Run] {
    if show_workflows(app) { app.teams.workflows.listed() } else { &[] }
}

fn shown(app: &App) -> bool {
    tree(app) || !workflow_rows(app).is_empty()
}

fn rows(app: &App) -> (Vec<Row>, Vec<Target>) {
    let views = if present() { runtime::views() } else { Vec::new() };
    let expanded = app.teams.idle_expanded && app.teams.focus.is_some();
    let mut listed = vec![Row { name: None, description: String::new(), right: String::new(), folded: false, agent: None }];
    let mut idle_shown = 0;
    let mut folded = 0;
    let mut kept = vec![Target::Main];
    for view in views {
        if view.idle {
            if idle_shown >= IDLE_ROWS && !expanded {
                folded += 1;
                continue;
            }
            idle_shown += 1;
        }
        listed.push(Row {
            name: Some(view.name.clone()),
            description: view.description.clone(),
            right: if view.idle { "idle".to_string() } else { seconds_text(view.since.elapsed()) },
            folded: false,
            agent: None,
        });
        kept.push(Target::Teammate(view));
    }
    if folded > 0 {
        let noun = if folded == 1 { "idle agent" } else { "idle agents" };
        listed.push(Row { name: None, description: format!("{folded} {noun}"), right: String::new(), folded: true, agent: None });
        kept.push(Target::IdleFold);
    }
    let now = Instant::now();
    for agent in app.teams.agents.listed() {
        if app.teams.agents.hidden(&agent.id) {
            continue;
        }
        listed.push(Row {
            name: Some(agent.name().to_string()),
            description: agent.description().to_string(),
            right: agent.status(now),
            folded: false,
            agent: Some((agent.id.clone(), agent.ended())),
        });
        kept.push(Target::Agent(agent.id.clone()));
    }
    if !tree(app) {
        listed.clear();
        kept.clear();
    }
    kept.extend(workflow_rows(app).iter().map(|run| Target::Workflow(run.id.clone())));
    (listed, kept)
}

fn shown_rows(app: &App, listed: &[Row]) -> (std::ops::Range<usize>, usize, usize) {
    let under = listed.len() - 1;
    // The selection's place among the rows under `main`; every row is selectable.
    let selected = app.teams.focus.filter(|focus| *focus > 0 && *focus <= under).map(|focus| focus - 1);
    let (start, end, above, below) = super::agent_rows::window(selected.unwrap_or(0), under);
    (start + 1..end + 1, above, below)
}

pub(super) fn height(app: &App) -> u16 {
    if !shown(app) {
        return 0;
    }
    let (listed, _) = rows(app);
    let tree = listed.len().checked_sub(1).map_or(0, |under| 1 + under.min(super::agent_rows::WINDOW) + usize::from(under > super::agent_rows::WINDOW));
    (1 + tree + workflow_rows(app).len()) as u16
}

pub(super) fn tree_lines(app: &App, width: u16) -> Vec<Line<'static>> {
    if !shown(app) {
        return Vec::new();
    }
    let (listed, kept) = rows(app);
    let workflows = workflow_rows(app);
    let mut lines = vec![Line::from("")];
    let tree_names = if listed.is_empty() { Vec::new() } else { listed[shown_rows(app, &listed).0].iter().filter_map(|row| row.name.as_deref()).collect() };
    let name_width = super::agent_rows::name_width(tree_names.into_iter().chain(workflows.iter().map(super::workflow_rows::Run::name)));
    if !listed.is_empty() {
        tree_part(app, &listed, name_width, width as usize, &mut lines);
    }
    let first = kept.len() - workflows.len();
    let layout = super::workflow_rows::Layout { prefix: 4, label: name_width, row: (width as usize).saturating_sub(2) };
    let now = Instant::now();
    for (index, run) in workflows.iter().enumerate() {
        let selected = app.teams.focus == Some(first + index);
        let pointer = if selected { Span::styled("\u{276f} ", Style::default().fg(selected_color())) } else { Span::raw("  ") };
        let mut spans = vec![pointer];
        spans.extend(super::workflow_rows::spans(run, &layout, selected, now, &app.theme));
        push_row(&mut lines, Line::from(spans), first + index, width as usize);
    }
    lines
}

fn push_row(lines: &mut Vec<Line<'static>>, mut line: Line<'static>, index: usize, width: usize) {
    super::hit::tag_rows(std::slice::from_mut(&mut line), &super::hit::Target::tree(index), 0, width.saturating_sub(2));
    lines.push(line);
}

fn tree_part(app: &App, listed: &[Row], name_width: usize, width: usize, lines: &mut Vec<Line<'static>>) {
    let (range, above, below) = shown_rows(app, listed);
    let viewing = app.teams.viewing.as_deref();
    for (index, row) in listed.iter().enumerate() {
        if index > 0 && !range.contains(&index) {
            continue;
        }
        let selected = app.teams.focus == Some(index);
        if row.folded {
            let (pointer, style) = if selected { ("\u{276f} ", Style::default().fg(selected_color())) } else { ("  ", app.theme.dim_style()) };
            let text = truncate_width(&format!("{pointer}\u{25ef} {}", row.description), width.saturating_sub(2));
            push_row(lines, Line::from(Span::styled(text, style)), index, width);
            continue;
        }
        let viewing_agent = app.teams.viewing_agent.as_ref().map(|(id, _)| id.as_str());
        let current = match (&row.name, &row.agent) {
            (None, _) => index == 0 && viewing.is_none() && viewing_agent.is_none(),
            (Some(_), Some((id, _))) => viewing_agent == Some(id.as_str()),
            (Some(name), None) => viewing == Some(name.as_str()),
        };
        let glyph = if current { "\u{23fa}" } else { "\u{25ef}" };
        let label = row.name.clone().unwrap_or_else(|| "main".to_string());
        let padded = format!("{label}{}", " ".repeat(name_width.saturating_sub(bun_width::width(&label)) + 2));
        let room = width.saturating_sub(4).saturating_sub(2);
        let right = if index == 0 && above > 0 { format!("\u{2191} {above} more ") } else { row.right.clone() };
        let right_width = bun_width::width(&right);
        let left_room = room.saturating_sub(if right.is_empty() { 0 } else { right_width + 2 });
        let body = if index == 0 { label.clone() } else { format!("{padded}{}", row.description) };
        let body = truncate_width(&body, left_room.max(1));
        let body = body.trim_end().to_string();
        let gap = room.saturating_sub(bun_width::width(&body) + right_width);
        let (prefix_style, text_style, right_style) = if selected {
            let color = Style::default().fg(selected_color());
            let text = if current { color.add_modifier(Modifier::BOLD) } else { color };
            (color, text, if current { Style::default().add_modifier(Modifier::BOLD) } else { Style::default() })
        } else if current {
            let bold = Style::default().add_modifier(Modifier::BOLD);
            (Style::default(), bold, bold)
        } else {
            (app.theme.dim_style(), app.theme.dim_style(), app.theme.dim_style())
        };
        let glyph_style = match row.agent {
            Some((_, Some(_))) => Style::default().fg(app.theme.error),
            _ => text_style,
        };
        if let Some(text) = row.agent.as_ref().and_then(|(id, _)| app.teams.agents.decoration(id)) {
            let mut spans = vec![
                Span::styled(if selected { "\u{276f} " } else { "  " }, prefix_style),
                Span::styled(glyph, glyph_style),
                Span::styled(" ", text_style),
            ];
            for mut span in super::status_line::output_spans(text, room) {
                if !selected && !current {
                    span.style = if span.style.fg.is_none() { app.theme.dim_style().patch(span.style) } else { span.style.add_modifier(Modifier::DIM) };
                }
                if current {
                    span.style = span.style.add_modifier(Modifier::BOLD);
                }
                spans.push(span);
            }
            push_row(lines, Line::from(spans), index, width);
            continue;
        }
        let mut spans = vec![
            Span::styled(if selected { "\u{276f} " } else { "  " }, prefix_style),
            Span::styled(glyph, glyph_style),
            Span::styled(" ", text_style),
            Span::styled(body, text_style),
        ];
        if !right.is_empty() {
            spans.push(Span::raw(" ".repeat(gap)));
            spans.push(Span::styled(right, if index == 0 { app.theme.dim_style() } else { right_style }));
        }
        push_row(lines, Line::from(spans), index, width);
    }
    if listed.len() - 1 > super::agent_rows::WINDOW {
        lines.push(if below > 0 {
            Line::from(Span::styled(format!("  \u{2193} {below} more"), app.theme.dim_style()))
        } else {
            Line::default()
        });
    }
}

pub(super) fn focus_footer(app: &App) -> Option<Line<'static>> {
    let focus = app.teams.focus?;
    if !shown(app) {
        return None;
    }
    let (_, kept) = rows(app);
    let viewing = app.teams.viewing.as_deref();
    let viewing_agent = app.teams.viewing_agent.as_ref().map(|(id, _)| id.as_str());
    let away = viewing.is_some() || viewing_agent.is_some();
    let mut parts: Vec<String> = match kept.get(focus) {
        Some(Target::Main) if !away => vec!["\u{2191}/\u{2193} to select".into()],
        Some(Target::Main) => vec!["enter to view".into()],
        Some(Target::Teammate(view)) if Some(view.name.as_str()) == viewing => vec!["\u{2191}/\u{2193} to select".into()],
        Some(Target::Teammate(_)) => vec!["enter to view".into(), "x to stop".into()],
        Some(Target::Agent(id)) if viewing_agent == Some(id.as_str()) => vec!["\u{2191}/\u{2193} to select".into()],
        Some(Target::Agent(id)) => {
            let running = app.teams.agents.listed().iter().any(|agent| &agent.id == id && agent.running());
            vec!["enter to view".into(), if running { "x to stop" } else { "x to clear" }.into()]
        }
        Some(Target::Workflow(id)) => {
            let running = app.teams.workflows.listed().iter().any(|run| &run.id == id && run.running());
            return Some(Line::from(vec![
                Span::raw("  "),
                Span::styled(format!("enter to view \u{b7} x to {}", if running { "stop" } else { "clear" }), app.theme.dim_style()),
            ]));
        }
        Some(Target::IdleFold) => vec!["enter to expand".into()],
        None => Vec::new(),
    };
    let running = runtime::views().iter().filter(|view| !view.idle).count() * usize::from(present())
        + app.teams.agents.listed().iter().filter(|agent| agent.running()).count();
    let columns = crossterm::terminal::size().map_or(80, |(columns, _)| columns);
    if !matches!(kept.get(focus), Some(Target::Main)) && running > 1 && columns >= 90 {
        parts.push(format!("{} to stop all agents", kb::shortcut("chat:killAgents", "Chat", "ctrl+x ctrl+k")));
    }
    Some(Line::from(vec![Span::raw("  "), Span::styled(parts.join(" \u{b7} "), app.theme.dim_style())]))
}

pub(super) fn manage_hint(app: &App) -> bool {
    tree(app)
}

pub(super) fn manage_action(app: &App) -> &'static str {
    if app.teams.agents.resume_hint() { "resume subagent" } else { "manage" }
}

pub(super) fn lead_wait_lines(app: &App, width: u16) -> Vec<Line<'static>> {
    let Some((tool, action)) = crate::teams::teammate_process::waiting_for_lead() else { return Vec::new() };
    let identity = crate::teams::teammate_process::identity();
    wait_box(&tool, &action, identity, !super::panel::screen_reader_mode(), &app.theme, width as usize)
}

fn wait_box(tool: &str, action: &str, identity: Option<&crate::teams::teammate_process::Identity>, bordered: bool, theme: &Theme, width: usize) -> Vec<Line<'static>> {
    let inner = if bordered { width.saturating_sub(4) } else { width }.max(1);
    let mut rows: Vec<Vec<Span<'static>>> = Vec::new();
    rows.push(vec![
        Span::styled(format!("{} ", super::mcp_panel::spinner_frame()), Style::default().fg(theme.text)),
        Span::styled("Waiting for team lead approval", Style::default().fg(theme.warning).add_modifier(Modifier::BOLD)),
    ]);
    if let Some((name, color)) = identity.and_then(|identity| identity.color.as_deref().map(|color| (identity.name.clone(), color))) {
        let style = member_color(Some(color), theme).map_or_else(Style::default, |color| Style::default().fg(color));
        let glyph = if cfg!(target_os = "macos") { "\u{23fa}" } else { "\u{25cf}" };
        rows.push(vec![Span::styled(format!("{glyph} "), style), Span::styled(format!("@{name}"), style.add_modifier(Modifier::BOLD))]);
    }
    let labels = [("Tool:", tool), ("Action:", action)];
    let label_width = labels.iter().map(|(label, _)| bun_width::width(label)).max().unwrap_or(0);
    for (label, value) in labels {
        let padded = format!("{label}{}", " ".repeat(label_width - bun_width::width(label) + 2));
        let room = inner.saturating_sub(bun_width::width(&padded)).max(1);
        rows.push(vec![Span::styled(padded, theme.dim_style()), Span::raw(truncate_width(value, room))]);
    }
    if let Some(identity) = identity {
        rows.push(vec![Span::styled(format!("Permission request sent to team \"{}\" leader", identity.team), theme.dim_style())]);
    }
    let border = Style::default().fg(theme.warning);
    let fit = |spans: Vec<Span<'static>>| -> (Vec<Span<'static>>, usize) {
        let mut used = 0;
        let mut out = Vec::new();
        for span in spans {
            let room = inner.saturating_sub(used);
            let text = if bun_width::width(&span.content) > room { truncate_width(&span.content, room) } else { span.content.to_string() };
            used += bun_width::width(&text);
            out.push(Span::styled(text, span.style));
        }
        (out, used)
    };
    if !bordered {
        return rows.into_iter().map(|spans| Line::from(fit(spans).0)).collect();
    }
    let rule = "\u{2500}".repeat(width.saturating_sub(2));
    let mut lines = vec![Line::from(Span::styled(format!("\u{256d}{rule}\u{256e}"), border))];
    for spans in rows {
        let (mut spans, used) = fit(spans);
        spans.insert(0, Span::styled("\u{2502} ", border));
        spans.push(Span::raw(" ".repeat(inner.saturating_sub(used))));
        spans.push(Span::styled(" \u{2502}", border));
        lines.push(Line::from(spans));
    }
    lines.push(Line::from(Span::styled(format!("\u{2570}{rule}\u{256f}"), border)));
    lines
}

pub(super) fn focus_tree(app: &mut App) -> bool {
    if !shown(app) {
        return false;
    }
    app.teams.focus = Some(0);
    app.teams.idle_expanded = false;
    true
}

pub(super) fn click(app: &mut App, index: usize) {
    if !shown(app) {
        return;
    }
    if app.teams.focus.is_none() {
        app.teams.idle_expanded = false;
    }
    let (_, kept) = rows(app);
    if let Some(target) = kept.into_iter().nth(index) {
        app.teams.focus = Some(index);
        open(app, target);
    }
}

fn open(app: &mut App, target: Target) {
    match target {
        Target::Main => leave(app),
        Target::Teammate(view) => enter(app, &view.name),
        Target::Agent(id) => enter_agent(app, &id),
        Target::Workflow(id) => {
            if !app.workflows.open_live(&app.rt, &id) {
                app.workflows.open(&app.rt);
            }
        }
        Target::IdleFold => app.teams.idle_expanded = true,
    }
}

pub(super) fn key(app: &mut App, key: &KeyEvent) -> bool {
    let Some(focus) = app.teams.focus else { return false };
    if !shown(app) {
        app.teams.focus = None;
        return false;
    }
    let (_, kept) = rows(app);
    let last = kept.len().saturating_sub(1);
    if key.modifiers.is_empty() && key.code == KeyCode::Char('x') {
        match kept.get(focus) {
            Some(Target::Teammate(view)) => {
                if app.teams.viewing.as_deref() == Some(view.name.as_str()) {
                    leave(app);
                }
                runtime::stop(&view.name);
                app.teams.focus = Some(focus.saturating_sub(1));
            }
            Some(Target::Agent(id)) => {
                let running = app.teams.agents.listed().iter().any(|agent| &agent.id == id && agent.running());
                if running {
                    app.teams.agents.note_user_stop(id);
                    let rt = app.rt.clone();
                    let id = id.clone();
                    let _ = tokio::task::spawn_blocking(move || crate::tools::task::stop_by_user(&rt, &id));
                } else {
                    app.teams.agents.clear(id);
                    app.teams.focus = Some(focus.saturating_sub(1));
                }
            }
            Some(Target::Workflow(id)) => {
                let running = app.teams.workflows.listed().iter().any(|run| &run.id == id && run.running());
                if running {
                    crate::workflow::stop_by_user(&app.rt, id);
                } else {
                    app.teams.workflows.clear(id);
                    app.teams.focus = focus.checked_sub(1).or((last > 0).then_some(0));
                }
            }
            Some(Target::Main | Target::IdleFold) | None => {}
        }
        return true;
    }
    match kb::action(key, &["Footer"]).as_deref() {
        Some("footer:down") => {
            app.teams.focus = Some((focus + 1).min(last));
            true
        }
        Some("footer:up") => {
            app.teams.focus = focus.checked_sub(1);
            true
        }
        Some("footer:clearSelection") => {
            app.teams.focus = None;
            true
        }
        Some("footer:openSelected") => {
            if let Some(target) = kept.into_iter().nth(focus) {
                open(app, target);
            }
            true
        }
        _ => {
            if key.code == KeyCode::Esc || key.code == KeyCode::Enter && key.modifiers == KeyModifiers::NONE {
                app.teams.focus = None;
                return true;
            }
            app.teams.focus = None;
            false
        }
    }
}

fn enter(app: &mut App, name: &str) {
    drop_command_state(app);
    app.teams.viewing = Some(name.to_string());
    app.teams.viewing_agent = None;
    app.teams.echoes.clear();
    app.scroll = 0;
    app.auto_scroll = true;
}

fn enter_agent(app: &mut App, task_id: &str) {
    let Some(name) = app.teams.agents.listed().iter().find(|agent| agent.id == task_id).map(|agent| agent.name().to_string()) else { return };
    drop_command_state(app);
    app.teams.viewing = None;
    app.teams.viewing_agent = Some((task_id.to_string(), name));
    app.teams.echoes.clear();
    app.scroll = 0;
    app.auto_scroll = true;
}

pub(super) fn view_recorded(app: &mut App, task_id: &str, name: &str, conversation: (Vec<crate::api::Message>, String)) {
    drop_command_state(app);
    app.teams.viewing = None;
    app.teams.viewing_agent = Some((task_id.to_string(), name.to_string()));
    app.teams.recorded = Some((task_id.to_string(), conversation.0, conversation.1));
    app.teams.echoes.clear();
    app.scroll = 0;
    app.auto_scroll = true;
}

fn leave(app: &mut App) {
    drop_command_state(app);
    app.teams.viewing = None;
    app.teams.viewing_agent = None;
    app.teams.recorded = None;
    app.teams.echoes.clear();
    app.auto_scroll = true;
}

pub(super) fn viewing_any(app: &App) -> bool {
    app.teams.viewing.is_some() || app.teams.viewing_agent.is_some()
}

pub(super) fn viewed_agent(app: &App) -> Option<String> {
    app.teams.viewing_agent.as_ref().map(|(task_id, _)| task_id.clone())
}

pub(super) fn esc_stops_agent(app: &App) -> bool {
    app.teams.viewing_agent.as_ref().is_some_and(|(task_id, _)| app.teams.agents.listed().iter().any(|agent| &agent.id == task_id && agent.running()))
}

pub(super) fn esc_returns_to_lead(app: &App) -> bool {
    app.teams.viewing.as_ref().is_some_and(|name| !runtime::views().iter().any(|view| &view.name == name))
}

pub(super) fn esc_view_hint(app: &App) -> Option<String> {
    if esc_stops_agent(app) {
        return Some("esc to stop".to_string());
    }
    esc_returns_to_lead(app).then(|| format!("{} to return to team lead", crate::keybindings::shortcut("chat:cancel", "Chat", "esc").to_lowercase()))
}

pub(super) fn escape(app: &mut App) -> bool {
    if let Some((task_id, _)) = app.teams.viewing_agent.clone() {
        if esc_stops_agent(app) {
            app.teams.agents.note_user_stop(&task_id);
            let rt = app.rt.clone();
            let _ = tokio::task::spawn_blocking(move || crate::tools::task::stop_by_user(&rt, &task_id));
        } else {
            leave(app);
        }
        return true;
    }
    let Some(name) = app.teams.viewing.clone() else { return false };
    if !runtime::interrupt(&name) {
        leave(app);
    }
    true
}

pub(super) fn echoes(app: &App) -> Vec<String> {
    app.teams.echoes.clone()
}

pub(super) fn show_view(app: &mut App, agent_id: Option<&str>) -> &'static str {
    let Some(id) = agent_id else {
        leave(app);
        return "shown";
    };
    match runtime::views().into_iter().find(|view| view.task_id == id || view.name == id) {
        Some(view) => {
            enter(app, &view.name);
            "shown"
        }
        None if app.teams.agents.listed().iter().any(|agent| agent.id == id) => {
            enter_agent(app, id);
            "shown"
        }
        None => "unknown",
    }
}

pub(super) fn submit(app: &mut App, text: &str) -> bool {
    if let Some((task_id, _)) = app.teams.viewing_agent.clone() {
        if text.trim().is_empty() || text.starts_with('/') {
            return false;
        }
        match crate::tools::task::tell_agent(&app.rt, &app.tx, &task_id, text.to_string()) {
            Ok(()) => app.teams.echoes.push(text.to_string()),
            Err(reason) => app.push_notice(reason),
        }
        return true;
    }
    let Some(name) = app.teams.viewing.clone() else { return false };
    if text.trim().is_empty() || text.starts_with('/') {
        return false;
    }
    if runtime::tell(&name, text.to_string()) {
        app.teams.echoes.push(text.to_string());
    }
    true
}

pub(super) fn viewed(app: &App) -> Option<(String, Option<Color>)> {
    let name = app.teams.viewing.clone()?;
    let color = runtime::views().into_iter().find(|view| view.name == name).and_then(|view| member_color(view.color.as_deref(), &app.theme));
    Some((name, color))
}

pub(super) fn placeholder(app: &App) -> Option<String> {
    let name = app.teams.viewing.as_deref().or(app.teams.viewing_agent.as_ref().map(|(_, name)| name.as_str()))?;
    let cut: String = if name.chars().count() > PLACEHOLDER_NAME {
        format!("{}\u{2026}", name.chars().take(PLACEHOLDER_NAME - 1).collect::<String>())
    } else {
        name.to_string()
    };
    Some(format!("Message @{cut}\u{2026}"))
}

pub(super) fn view_rule(app: &App, width: usize) -> Option<Line<'static>> {
    let (name, color) = viewed(app)?;
    let color = color.unwrap_or(app.theme.border);
    let line = Style::default().fg(color);
    let label = format!(" @{name} ");
    let label_width = bun_width::width(&label);
    if label_width + 1 >= width {
        return Some(Line::from(Span::styled("\u{2500}".repeat(width), line)));
    }
    Some(Line::from(vec![
        Span::styled("\u{2500}".repeat(width - label_width - 1), line),
        Span::styled(label, Style::default().fg(super::ask_dialog::inverse_text(&app.theme)).bg(color)),
        Span::styled("\u{2500}", line),
    ]))
}

pub(super) fn view_color(app: &App) -> Option<Color> {
    viewed(app).and_then(|(_, color)| color)
}

fn opening_text(prompt: &str) -> String {
    let (blocks, _) = parse(prompt);
    blocks.into_iter().next().map(|block| block.content).unwrap_or_else(|| prompt.to_string())
}

fn pane_items(app: &App, name: &str) -> Option<Vec<UiItem>> {
    let task_id = runtime::views().into_iter().find(|view| view.name == name)?.task_id;
    let (messages, prompt) = runtime::conversation(&task_id)?;
    let (color, asked) = (
        runtime::views().into_iter().find(|view| view.name == name).and_then(|view| view.color),
        opening_text(&prompt),
    );
    let mut messages = messages;
    if messages.is_empty() {
        messages.push(crate::api::Message::user(prompt));
    }
    let structured = std::collections::HashMap::new();
    let mut items = super::restored_items(&messages, &app.model, &structured, &[], &[], &app.clock, false);
    for item in &mut items {
        if let UiItem::User(text) = item {
            if text.contains("<teammate-message") {
                *item = UiItem::TeamMail(std::mem::take(text));
            }
        }
    }
    for echo in &app.teams.echoes {
        let shown = messages.iter().any(|message| {
            message.role == "user"
                && message.content.iter().any(|block| matches!(block, crate::api::ContentBlock::Text { text, .. } if text.contains(echo.as_str())))
        });
        if !shown {
            items.push(UiItem::User(echo.clone().into()));
        }
    }
    items.insert(0, UiItem::TeamView { name: name.to_string(), color, prompt: asked });
    Some(items)
}

fn agent_items(app: &App, task_id: &str) -> Option<Vec<UiItem>> {
    let (mut messages, prompt) = crate::tools::task::team::conversation(&app.rt, task_id).or_else(|| {
        app.teams.recorded.as_ref().filter(|(id, ..)| id == task_id).map(|(_, messages, prompt)| (messages.clone(), prompt.clone()))
    })?;
    if messages.is_empty() {
        messages.push(crate::api::Message::user(prompt));
    }
    let structured = std::collections::HashMap::new();
    let mut items = super::restored_items(&messages, &app.model, &structured, &[], &[], &app.clock, false);
    for echo in &app.teams.echoes {
        let shown = messages.iter().any(|message| {
            message.role == "user"
                && message.content.iter().any(|block| matches!(block, crate::api::ContentBlock::Text { text, .. } if text.contains(echo.as_str())))
        });
        if !shown {
            items.push(UiItem::User(echo.clone().into()));
        }
    }
    Some(items)
}

pub(super) fn enter_draw(app: &mut App) -> bool {
    if let Some((task_id, _)) = app.teams.viewing_agent.clone() {
        let Some(items) = agent_items(app, &task_id) else {
            leave(app);
            return false;
        };
        app.teams.stash = Some(std::mem::replace(&mut app.items, items.into()));
        return true;
    }
    let Some(name) = app.teams.viewing.clone() else { return false };
    if !present() {
        app.teams.viewing = None;
        return false;
    }
    let Some(items) = pane_items(app, &name) else {
        app.teams.viewing = None;
        return false;
    };
    app.teams.stash = Some(std::mem::replace(&mut app.items, items.into()));
    true
}

pub(super) fn leave_draw(app: &mut App) {
    if let Some(items) = app.teams.stash.take() {
        app.items = items;
    }
}

pub(super) fn view_header(name: &str, color: Option<&str>, prompt: &str, width: u16, theme: &Theme) -> Vec<Line<'static>> {
    let name_style = Style::default().fg(member_color(color, theme).unwrap_or(Color::Reset)).add_modifier(Modifier::BOLD);
    let first = vec![
        Span::raw("Viewing "),
        Span::styled(format!("@{name}"), name_style),
        Span::styled(" \u{b7} esc to return", theme.dim_style()),
    ];
    let asked = prompt.lines().next().unwrap_or("");
    vec![
        Line::from(""),
        Line::from(first),
        Line::from(Span::styled(truncate_width(asked, width as usize), theme.dim_style())),
    ]
}

pub(super) fn tick(app: &mut App, now: Instant) {
    refresh_agents(app, now);
    refresh_workflows(app, now);
    if on() {
        let spawned = runtime::spawned_count();
        while app.teams.spawned_seen < spawned {
            app.teams.spawned_seen += 1;
            notice(app, "teammate-spawn", "started", now);
        }
        if runtime::alive() == 0 {
            if let Some(held) = app.teams.held.take() {
                if matches!(app.items.get(held.index), Some(UiItem::Gap)) {
                    let time = Some(app.clock.done(chrono::Utc::now(), chrono::Utc::now()));
                    app.items[held.index] = UiItem::TurnDone { seconds: held.since.elapsed().as_secs(), verb: held.verb, time };
                }
            }
            if app.teams.viewing.take().is_some() {
                app.teams.echoes.clear();
            }
        } else if app.teams.viewing.as_ref().is_some_and(|name| !runtime::views().iter().any(|view| &view.name == name)) {
            leave(app);
        }
    }
    if !shown(app) {
        app.teams.focus = None;
    } else if let Some(focus) = app.teams.focus {
        let (_, kept) = rows(app);
        let last = kept.len().saturating_sub(1);
        if focus > last {
            app.teams.focus = Some(last);
        }
    }
}

fn refresh_workflows(app: &mut App, now: Instant) {
    let rt = app.rt.clone();
    let running: Vec<crate::tools::TaskInfo> = rt.running_tasks().into_iter().filter(|task| task.task_type == "local_workflow").collect();
    let ultracode = crate::effort_command::ultracode_on() && crate::effort_command::ultracode_available(&app.model);
    let cached = app.teams.workflow_caps.filter(|(at, _)| now.saturating_duration_since(*at) < Duration::from_secs(1));
    let cwd = app.cwd.clone();
    let mut read = None;
    app.teams.workflows.refresh(
        &running,
        |id| super::workflow_rows::tracked(&rt, id),
        || {
            if ultracode {
                return None;
            }
            let caps = match cached {
                Some((_, caps)) => caps,
                None => super::workflow_rows::caps(crate::effort_command::size_guideline_setting(&cwd)),
            };
            read = Some(caps);
            caps
        },
        now,
    );
    if cached.is_none() {
        if let Some(caps) = read {
            app.teams.workflow_caps = Some((now, caps));
        }
    }
}

fn refresh_agents(app: &mut App, now: Instant) {
    let rt = app.rt.clone();
    let running: Vec<crate::tools::TaskInfo> = rt
        .running_tasks()
        .into_iter()
        .filter(|task| task.task_type == "local_agent" && !rt.observers.is_observer_agent(Some(&task.task_id)))
        .collect();
    app.teams.agents.refresh(
        &running,
        |id| crate::tools::task::listed_subagents(&rt).into_iter().find(|agent| agent.id == id).map(|agent| agent.status),
        now,
    );
}

fn notice(app: &mut App, key: &str, verb: &str, now: Instant) {
    let count = app
        .notifications
        .text_of(key)
        .and_then(|text| text.split_whitespace().next().and_then(|digits| digits.parse::<usize>().ok()))
        .unwrap_or(0)
        + 1;
    let text = if count == 1 { format!("1 teammate {verb}") } else { format!("{count} teammates {verb}") };
    let mut note = notifications::Notification::text(key, text, None, notifications::Priority::Low).timeout(NOTICE);
    note.fold = true;
    app.notifications.add(note, now);
}

pub(super) fn hold_turn_done(app: &mut App, seconds: u64, verb: &'static str) -> bool {
    if !present() {
        return false;
    }
    let since = match &app.teams.held {
        Some(held) => held.since,
        None => Instant::now().checked_sub(Duration::from_secs(seconds)).unwrap_or_else(Instant::now),
    };
    app.items.push(UiItem::Gap);
    app.teams.held = Some(Held { index: app.items.len() - 1, since, verb });
    true
}

pub(super) struct Block {
    pub teammate: String,
    pub color: Option<String>,
    pub summary: Option<String>,
    pub content: String,
    pub unverified: bool,
}

fn unescape(text: &str) -> String {
    text.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
}

fn attribute(tag: &str, name: &str) -> Option<String> {
    let marker = format!(" {name}=\"");
    let start = tag.find(&marker)? + marker.len();
    let end = tag[start..].find('"')? + start;
    Some(unescape(&tag[start..end]))
}

pub(super) fn parse(text: &str) -> (Vec<Block>, String) {
    const CLOSE: &str = "</teammate-message>";
    let mut rest = text.strip_prefix("Another Claude session sent a message:\n").unwrap_or(text);
    let mut blocks = Vec::new();
    loop {
        let trimmed = rest.trim_start();
        if !trimmed.starts_with("<teammate-message ") {
            return (blocks, rest.trim().to_string());
        }
        let Some(open_end) = trimmed.find('>') else { return (blocks, rest.trim().to_string()) };
        let tag = &trimmed[..open_end];
        let body_start = open_end + 1;
        let body = &trimmed[body_start..];
        let body = body.strip_prefix('\n').unwrap_or(body);
        // A closing tag on its own line can also be followed by unparsed text.
        // Ignore tag-like text embedded in a message line.
        let mut close = None;
        let mut from = 0;
        while let Some(found) = body[from..].find(CLOSE) {
            let at = from + found;
            let tail = &body[at + CLOSE.len()..];
            let after = tail.trim_start();
            if after.is_empty() || after.starts_with("<teammate-message ")
                || ((at == 0 || body.as_bytes()[at - 1] == b'\n')
                    && (tail.starts_with('\n') || tail.starts_with("\r\n"))) {
                close = Some(at);
                break;
            }
            from = at + CLOSE.len();
        }
        let (content, tail) = match close {
            Some(at) => (&body[..at], &body[at + CLOSE.len()..]),
            None => (body, ""),
        };
        blocks.push(Block {
            teammate: attribute(tag, "teammate_id").unwrap_or_default(),
            color: attribute(tag, "color"),
            summary: attribute(tag, "summary"),
            content: content.trim_end_matches('\n').to_string(),
            unverified: attribute(tag, "verified").as_deref() == Some("false"),
        });
        rest = tail;
    }
}

fn display_name(id: &str) -> String {
    if id == "leader" {
        return "leader".to_string();
    }
    let cleaned: String = id.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() { "teammate".to_string() } else { cleaned }
}

fn frame_of(content: &str) -> Option<serde_json::Value> {
    let trimmed = content.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    serde_json::from_str(trimmed).ok()
}

fn idle_lines(name: &str, color: Option<Color>, view: &protocol::IdleView, theme: &Theme, width: usize) -> Vec<Line<'static>> {
    let (bullet, verb) = match view.idle_reason.as_deref() {
        Some("failed") => (theme.error, "failed"),
        Some("interrupted") => (theme.warning, "was interrupted"),
        _ => (theme.success, "finished"),
    };
    let mut head = vec![
        Span::styled("\u{23fa} ", Style::default().fg(bullet)),
        Span::raw("Teammate "),
        Span::styled(format!("@{name}"), Style::default().fg(color.unwrap_or(Color::Reset)).add_modifier(Modifier::BOLD)),
        Span::raw(format!(" {verb}")),
    ];
    if let Some(reason) = view.failure_reason.as_deref().filter(|reason| !reason.trim().is_empty()) {
        let first = reason.lines().next().unwrap_or("");
        head.push(Span::styled(format!(": {}", truncate_width(first, width.saturating_sub(40).max(10))), theme.dim_style()));
    }
    let mut lines = vec![Line::from(""), Line::from(head)];
    if let Some(result) = view.result.as_deref().map(str::trim).filter(|result| !result.is_empty()) {
        let first = result.lines().next().unwrap_or("");
        let cut = truncate_width(first, width.saturating_sub(2).max(4));
        let preview = if cut == first && result.lines().count() == 1 { cut } else { format!("{}\u{2026}", cut.trim_end_matches('\u{2026}')) };
        lines.push(Line::from(vec![Span::raw("  "), Span::styled(preview, theme.dim_style())]));
    }
    lines
}

fn boxed(width: usize, border: Style, title: Vec<Span<'static>>, parts: Vec<Vec<Line<'static>>>, theme: &Theme) -> Vec<Line<'static>> {
    let inner = width.saturating_sub(4).max(1);
    let row = |spans: Vec<Span<'static>>, used: usize| -> Line<'static> {
        let mut line = vec![Span::styled("\u{2502} ", border)];
        line.extend(spans);
        line.push(Span::raw(" ".repeat(inner.saturating_sub(used))));
        line.push(Span::styled(" \u{2502}", border));
        Line::from(line)
    };
    let spans_width = |spans: &[Span<'_>]| spans.iter().map(|span| bun_width::width(span.content.as_ref())).sum::<usize>();
    let mut lines = vec![Line::from(""), Line::from(Span::styled(format!("\u{256d}{}\u{256e}", "\u{2500}".repeat(width.saturating_sub(2))), border))];
    let used = spans_width(&title);
    lines.push(row(title, used));
    for part in parts {
        lines.push(row(Vec::new(), 0));
        for line in part {
            let used = spans_width(&line.spans);
            lines.push(row(line.spans, used));
        }
    }
    lines.push(Line::from(Span::styled(format!("\u{2570}{}\u{256f}", "\u{2500}".repeat(width.saturating_sub(2))), border)));
    let _ = theme;
    lines
}

fn section(width: usize, text: Vec<Span<'static>>) -> Vec<Line<'static>> {
    let dashes = Line::from(Span::styled("\u{254c}".repeat(width.saturating_sub(4).max(1)), Style::default().fg(rgb(80, 80, 80))));
    let mut body = vec![Span::raw(" ")];
    body.extend(text);
    vec![dashes.clone(), Line::from(body), dashes]
}

fn plain_span(text: impl Into<String>) -> Span<'static> {
    Span::raw(text.into())
}

fn frame_lines(name: &str, frame: &serde_json::Value, theme: &Theme, width: usize) -> Option<Vec<Line<'static>>> {
    let text = |key: &str| frame.get(key).and_then(serde_json::Value::as_str).map(str::trim).filter(|value| !value.is_empty());
    let bold = Style::default().add_modifier(Modifier::BOLD);
    match frame.get("type").and_then(serde_json::Value::as_str)? {
        "shutdown_rejected" => {
            let border = theme.dim_style();
            let reason = text("reason").unwrap_or("").to_string();
            Some(boxed(
                width,
                border,
                vec![Span::styled(format!("Shutdown rejected by {name}"), border.add_modifier(Modifier::BOLD))],
                vec![
                    section(width, vec![plain_span(format!("Reason: {reason}"))]),
                    vec![Line::from(Span::styled("Teammate is still working. You can ask it to shut down again later.", theme.dim_style()))],
                ],
                theme,
            ))
        }
        "shutdown_request" => {
            let border = Style::default().fg(theme.warning);
            let mut parts = Vec::new();
            if let Some(reason) = text("reason") {
                parts.push(vec![Line::from(plain_span(format!("Reason: {reason}")))]);
            }
            Some(boxed(width, border, vec![Span::styled(format!("Shutdown request from {name}"), border.add_modifier(Modifier::BOLD))], parts, theme))
        }
        "task_assignment" => {
            let border = Style::default().fg(theme.agent_color("cyan").unwrap_or(theme.accent));
            let id = text("taskId").unwrap_or("");
            let mut parts = Vec::new();
            if let Some(subject) = text("subject") {
                parts.push(vec![Line::from(Span::styled(subject.to_string(), bold))]);
            }
            if let Some(description) = text("description") {
                parts.push(vec![Line::from(Span::styled(truncate_width(description.lines().next().unwrap_or(""), width.saturating_sub(4)), theme.dim_style()))]);
            }
            Some(boxed(width, border, vec![Span::styled(format!("Task #{id} assigned by {name}"), border.add_modifier(Modifier::BOLD))], parts, theme))
        }
        "plan_approval_request" => {
            let border = Style::default().fg(theme.mode_plan);
            let mut parts = Vec::new();
            if let Some(content) = text("planContent") {
                parts.push(section(width, content.lines().map(|line| plain_span(line.to_string())).take(1).collect()));
            }
            if let Some(path) = text("planFilePath") {
                parts.push(vec![Line::from(Span::styled(format!("Plan file: {path}"), theme.dim_style()))]);
            }
            Some(boxed(width, border, vec![Span::styled(format!("Plan Approval Request from {name}"), border.add_modifier(Modifier::BOLD))], parts, theme))
        }
        "plan_approval_response" => {
            let approved = frame.get("approved").and_then(serde_json::Value::as_bool).unwrap_or(false);
            let (border, title) = if approved {
                (Style::default().fg(theme.success), format!("\u{2714} Plan approved by {name}"))
            } else {
                (Style::default().fg(theme.error), format!("\u{2718} Plan rejected by {name}"))
            };
            let mut parts = Vec::new();
            if let Some(feedback) = text("feedback") {
                parts.push(section(width, vec![plain_span(format!("Feedback: {feedback}"))]));
            }
            parts.push(vec![Line::from(if approved {
                plain_span("You can now proceed with implementation. Your plan mode restrictions have been lifted.")
            } else {
                Span::styled("Please revise your plan based on the feedback and call ExitPlanMode again.", theme.dim_style())
            })]);
            Some(boxed(width, border, vec![Span::styled(title, border.add_modifier(Modifier::BOLD))], parts, theme))
        }
        _ => None,
    }
}

pub(super) fn mail_lines(text: &str, width: u16, theme: &Theme, expanded: bool) -> Vec<Line<'static>> {
    if let Some(peer) = peer_message(text) {
        return peer.lines(width as usize, theme, expanded);
    }
    let width = width as usize;
    let (blocks, unparsed) = parse(text);
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut pending: Option<(String, usize)> = None;
    let flush = |lines: &mut Vec<Line<'static>>, pending: &mut Option<(String, usize)>| {
        if let Some((name, count)) = pending.take() {
            let noun = if count == 1 { "Message".to_string() } else { format!("{count} messages") };
            lines.push(Line::from(""));
            lines.push(Line::from(vec![
                Span::styled("\u{203a} ", theme.dim_style()),
                Span::styled(format!("{noun} from @{name} ({} to expand)", super::transcript_key()), theme.dim_style()),
            ]));
        }
    };
    for block in &blocks {
        let name = display_name(&block.teammate);
        let color = member_color(block.color.as_deref(), theme);
        let content = block.content.trim();
        let frame = frame_of(content).filter(|_| !block.unverified);
        if let Some(frame) = &frame {
            if frame.get("type").and_then(serde_json::Value::as_str) == Some("idle_notification") && block.summary.is_none() {
                flush(&mut lines, &mut pending);
                if let Some(view) = protocol::parse_idle(content) {
                    lines.extend(idle_lines(&name, color, &view, theme, width));
                    continue;
                }
            }
            // A stop is told in the footer (`1 teammate shut down`), not in the transcript.
            if matches!(frame.get("type").and_then(serde_json::Value::as_str), Some("teammate_terminated" | "shutdown_approved")) {
                continue;
            }
            if let Some(box_lines) = frame_lines(&name, frame, theme, width) {
                flush(&mut lines, &mut pending);
                lines.extend(box_lines);
                lines.push(Line::from(""));
                continue;
            }
        }
        if expanded {
            flush(&mut lines, &mut pending);
            lines.push(Line::from(""));
            let mut head = vec![Span::styled(format!("@ {name}\u{276f}"), Style::default().fg(color.unwrap_or(Color::Reset)))];
            if let Some(summary) = block.summary.as_deref().filter(|summary| !summary.trim().is_empty()) {
                head.push(Span::raw(format!(" {summary}")));
            }
            lines.push(Line::from(head));
            for line in content.lines() {
                lines.push(Line::from(format!("  {line}")));
            }
            continue;
        }
        match &mut pending {
            Some((who, count)) if *who == name => *count += 1,
            _ => {
                flush(&mut lines, &mut pending);
                pending = Some((name, 1));
            }
        }
    }
    flush(&mut lines, &mut pending);
    if !unparsed.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(unparsed));
    }
    lines
}

struct PeerRow {
    name: String,
    plugin: Option<String>,
    body: String,
}

const PEER_OPEN: &str = "<cross-session-message";
const PEER_CLOSE: &str = "</cross-session-message>";

fn shaped_name(text: &str) -> String {
    static INVISIBLE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"[\p{Cf}\p{Cc}\p{Zl}\p{Zp}]").expect("invisible pattern"));
    let stripped = INVISIBLE.replace_all(text, "");
    let trimmed = stripped.trim();
    if trimmed.chars().count() > 64 {
        format!("{}\u{2026}", trimmed.chars().take(64).collect::<String>())
    } else {
        trimmed.to_string()
    }
}

fn decode_component(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = text.get(index + 1..index + 3).and_then(|pair| u8::from_str_radix(pair, 16).ok());
            let Some(byte) = hex else { return text.to_string() };
            out.push(byte);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_string())
}

fn address_name(address: &str) -> String {
    if let Some(path) = address.strip_prefix("uds:") {
        let path = decode_component(path);
        let file = path.rsplit(['/', '\\']).next().unwrap_or(&path);
        return file.strip_suffix(".sock").unwrap_or(file).to_string();
    }
    if address.starts_with("bridge:") {
        return "(untitled)".to_string();
    }
    address.to_string()
}

fn peer_message(text: &str) -> Option<PeerRow> {
    let rest = text.strip_prefix(PEER_OPEN)?;
    let tag_end = rest.find('>')?;
    let (tag, after) = (&rest[..tag_end], &rest[tag_end + 1..]);
    if tag.chars().next().is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '-') {
        return None;
    }
    let value = |name: &str| -> Option<String> {
        let marker = format!("{name}=\"");
        let start = tag.match_indices(&marker).find(|(at, _)| tag[..*at].ends_with(' ')).map(|(at, _)| at + marker.len())?;
        let end = tag[start..].find('"')? + start;
        Some(tag[start..end].to_string())
    };
    let from_name = value("from-name").map(|name| shaped_name(&name)).filter(|name| !name.is_empty());
    let from = value("from").map(|from| shaped_name(&address_name(&from))).filter(|name| !name.is_empty());
    let body = after.strip_prefix('\n').unwrap_or(after);
    let body = body.strip_suffix(PEER_CLOSE).map(|body| body.strip_suffix('\n').unwrap_or(body)).unwrap_or(body);
    Some(PeerRow {
        name: from_name.or(from).unwrap_or_else(|| "peer".to_string()),
        plugin: value("from-plugin").map(|plugin| shaped_name(&plugin)).filter(|plugin| !plugin.is_empty()),
        body: body.to_string(),
    })
}

fn row_name(name: &str) -> String {
    static OTHER: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"[^\p{L}\p{N}._-]+").expect("name pattern"));
    let dashed = OTHER.replace_all(&shaped_name(name), "-").into_owned();
    let trimmed = dashed.trim_matches(['.', '_', '-']);
    if !trimmed.chars().any(char::is_alphanumeric) {
        return String::new();
    }
    if trimmed.chars().count() > 20 {
        format!("{}\u{2026}", trimmed.chars().take(20).collect::<String>())
    } else {
        trimmed.to_string()
    }
}

fn preview(body: &str) -> String {
    const LINE: usize = 2048;
    const KEPT: usize = 512;
    for line in body.split('\n') {
        let whole = line.chars().count() <= LINE;
        let head: String = line.chars().take(LINE).map(|c| if c.is_control() { ' ' } else { c }).collect();
        let collapsed = head.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() && whole {
            continue;
        }
        let kept: String = collapsed.chars().take(KEPT).collect();
        let cut = !whole || kept.chars().count() < collapsed.chars().count();
        let text = if cut { format!("{kept}\u{2026}") } else { kept };
        return crate::scheduled_firing::truncate_width(&text, 120);
    }
    String::new()
}

impl PeerRow {
    fn lines(&self, _width: usize, theme: &Theme, expanded: bool) -> Vec<Line<'static>> {
        let dim = theme.dim_style();
        let mut lines = vec![Line::from("")];
        if !expanded {
            let name = Some(row_name(&self.name)).filter(|name| !name.is_empty()).unwrap_or_else(|| "peer".to_string());
            let mut spans = vec![Span::styled("\u{203a} ", dim), Span::styled(format!("Message from @{name}"), dim)];
            let line = preview(&self.body);
            if !line.is_empty() {
                spans.push(Span::styled(format!(": {line}"), dim.add_modifier(Modifier::ITALIC)));
            }
            spans.push(Span::styled(format!(" ({} to expand)", super::transcript_key()), dim));
            lines.push(Line::from(spans));
            return lines;
        }
        let mut head = vec![Span::raw(format!("@ {}", self.name))];
        if let Some(plugin) = &self.plugin {
            head.push(Span::styled(format!(" <{plugin} plugin>"), dim));
        }
        head.push(Span::raw("\u{276f}"));
        lines.push(Line::from(head));
        lines.extend(self.body.lines().map(|line| Line::from(format!("  {line}"))));
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_delivery_parses_into_its_envelopes() {
        let text = "<teammate-message teammate_id=\"a\" color=\"blue\" summary=\"one\">\nfirst\n</teammate-message>\n\n<teammate-message teammate_id=\"b\">\nsecond </teammate-message> still second\n</teammate-message>";
        let (blocks, rest) = parse(text);
        assert_eq!(blocks.len(), 2);
        assert_eq!((blocks[0].teammate.as_str(), blocks[0].color.as_deref(), blocks[0].summary.as_deref()), ("a", Some("blue"), Some("one")));
        assert_eq!(blocks[0].content, "first");
        assert_eq!(blocks[1].content, "second </teammate-message> still second");
        assert!(rest.is_empty());
    }

    #[test]
    fn a_wrapped_delivery_loses_its_framing() {
        let text = "Another Claude session sent a message:\n<teammate-message teammate_id=\"w\">\nhi\n</teammate-message>\n\nThis came from another Claude session.";
        let (blocks, rest) = parse(text);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].content, "hi");
        assert_eq!(rest, "This came from another Claude session.");
    }

    #[test]
    fn idle_mail_is_a_finished_row_and_a_message_is_a_collapsed_row() {
        let theme = Theme::default();
        let idle = serde_json::json!({ "type": "idle_notification", "from": "w", "idleReason": "available", "result": "all done" }).to_string();
        let text = format!(
            "<teammate-message teammate_id=\"w\" color=\"blue\">\n{idle}\n</teammate-message>\n\n<teammate-message teammate_id=\"w\">\nhello\n</teammate-message>\n\n<teammate-message teammate_id=\"w\">\nagain\n</teammate-message>"
        );
        let rendered: Vec<String> = mail_lines(&text, 80, &theme, false)
            .iter()
            .map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>())
            .collect();
        assert_eq!(rendered[1], "\u{23fa} Teammate @w finished");
        assert_eq!(rendered[2], "  all done");
        assert_eq!(rendered[4], "\u{203a} 2 messages from @w (ctrl+o to expand)");
    }

    #[tokio::test]
    async fn the_footer_of_a_view_esc_acts_on_says_what_esc_does() {
        let cwd = crate::platform::canonicalize(&std::env::temp_dir()).unwrap().join(format!("esc-view-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let (mut app, _events) = crate::tui::App::for_test(&cwd);
        let render = |app: &App| {
            let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 1)).unwrap();
            terminal.draw(|f| app.draw_status(f, f.area())).unwrap();
            let buffer = terminal.backend().buffer().clone();
            (0..buffer.area.width).map(|x| buffer[(x, 0)].symbol().to_string()).collect::<String>()
        };
        assert!(!render(&app).contains("to stop"));
        let task = crate::tools::TaskInfo { task_id: "a1".into(), run_id: "r1".into(), description: "work".into(), task_type: "local_agent".into(), subagent_type: Some("Explore".into()) };
        app.teams.agents.refresh(&[task], |_| None, Instant::now());
        app.teams.viewing_agent = Some(("a1".into(), "Explore".into()));
        app.streaming = true;
        let row = render(&app);
        assert!(row.contains("esc to stop"), "{row}");
        assert!(!row.contains("esc to interrupt"), "{row}");
        app.teams.viewing_agent = None;
        app.teams.viewing = Some("gone".into());
        let row = render(&app);
        assert!(row.contains("esc to return to team lead"), "{row}");
        assert!(escape(&mut app));
        assert!(app.teams.viewing.is_none());
        assert!(!render(&app).contains("team lead"));
        app.streaming = false;
        let _ = std::fs::remove_dir_all(&cwd);
        std::mem::forget(app);
    }

    #[test]
    fn a_stopped_teammate_draws_nothing() {
        let frame = serde_json::json!({ "type": "teammate_terminated", "message": "w has shut down." }).to_string();
        let text = format!("<teammate-message teammate_id=\"system\">\n{frame}\n</teammate-message>");
        assert!(mail_lines(&text, 80, &Theme::default(), false).is_empty());
    }

    #[test]
    fn another_sessions_message_collapses_to_its_sender_and_first_line() {
        let theme = Theme::default();
        let text = "<cross-session-message from=\"uds:%2Ftmp%2Fcc-socks%2F4242.sock\" from-name=\"my worker!\">\n\n  run   the tests\nthen report\n</cross-session-message>";
        let render = |expanded: bool| -> Vec<String> {
            mail_lines(text, 80, &theme, expanded).iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect()
        };
        assert_eq!(render(false), vec!["".to_string(), "\u{203a} Message from @my-worker: run the tests (ctrl+o to expand)".to_string()]);
        assert_eq!(render(true), vec!["", "@ my worker!\u{276f}", "  ", "    run   the tests", "  then report"]);
        let unnamed = "<cross-session-message from=\"uds:%2Ftmp%2Fcc-socks%2F4242.sock\">\nhi\n</cross-session-message>";
        let row: Vec<String> = mail_lines(unnamed, 80, &theme, false).iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect();
        assert_eq!(row[1], "\u{203a} Message from @4242: hi (ctrl+o to expand)");
        assert_eq!(row_name("..."), "");
        assert_eq!(row_name("abcdefghijklmnopqrstuvwxyz"), "abcdefghijklmnopqrst\u{2026}");
    }

    #[test]
    fn commands_for_the_main_conversation_are_named_for_the_view() {
        assert_eq!(
            leader_command("fast", "fast", false, false),
            Some(LeaderCommand::Block("/fast changes the main conversation's fast mode, not this agent's".into()))
        );
        assert_eq!(
            leader_command("model", "model", true, false),
            Some(LeaderCommand::Block("/model changes the team lead's model, not this teammate's".into()))
        );
        assert_eq!(leader_command("effort", "effort", true, false), None);
        assert_eq!(
            leader_command("effort", "effort", true, true),
            Some(LeaderCommand::Block("/effort changes the team lead's effort, not this teammate's".into()))
        );
        assert_eq!(
            leader_command("clear", "reset", true, false),
            Some(LeaderCommand::Confirm {
                title: "/reset acts on the team lead's conversation, not this teammate".into(),
                yes: "Run /reset on the team lead's conversation".into(),
            })
        );
        assert_eq!(leader_command("help", "help", false, false), None);
    }

    #[test]
    fn clear_in_an_agents_view_asks_first_and_runs_on_the_resubmit_after_yes() {
        let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let mut state = State::default();
        assert!(state.hold("/model opus", "a1".into(), false).1, "model is refused here");
        assert_eq!(state.hold("hello", "a1".into(), false), (None, false));
        assert_eq!(state.hold("/clear", "a1".into(), false), (None, true));
        let asked = state.command_confirm.as_ref().expect("asked");
        assert_eq!(asked.title, "/clear acts on the main conversation, not this agent");
        assert!(!asked.yes, "No starts focused");
        state.confirm_key(&press(KeyCode::Up));
        assert!(state.command_confirm.as_ref().unwrap().yes);
        state.confirm_key(&press(KeyCode::Home));
        assert!(!state.command_confirm.as_ref().unwrap().yes);
        state.confirm_key(&press(KeyCode::Up));
        state.confirm_key(&press(KeyCode::PageUp));
        assert!(!state.confirm_key(&press(KeyCode::Enter)));
        assert!(state.command_confirm.is_none());
        state.hold("/clear", "a1".into(), false);
        state.confirm_key(&press(KeyCode::Up));
        assert!(state.confirm_key(&press(KeyCode::Enter)));
        assert_eq!(state.hold("/clear", "a1".into(), false), (None, false));
        assert_eq!(state.hold("/clear", "a1".into(), false), (None, true), "the pass is spent");
    }

    #[test]
    fn a_request_waiting_for_the_lead_is_a_warning_box_naming_the_teammate_tool_and_action() {
        let theme = Theme::default();
        let identity = crate::teams::teammate_process::Identity {
            agent_id: "worker-one@probe-team".into(),
            name: "worker-one".into(),
            team: "probe-team".into(),
            color: Some("blue".into()),
            ..Default::default()
        };
        let text = |lines: &[Line<'static>]| lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>()).collect::<Vec<_>>();
        let boxed = wait_box("Bash", "List files", Some(&identity), true, &theme, 40);
        let rows = text(&boxed);
        let glyph = if cfg!(target_os = "macos") { "\u{23fa}" } else { "\u{25cf}" };
        assert_eq!(rows.len(), 7, "{rows:#?}");
        assert_eq!(rows[0], format!("\u{256d}{}\u{256e}", "\u{2500}".repeat(38)));
        assert!(rows[1].starts_with("\u{2502} ") && rows[1].contains(" Waiting for team lead approval") && rows[1].ends_with(" \u{2502}"), "{}", rows[1]);
        assert!(rows[2].starts_with(&format!("\u{2502} {glyph} @worker-one ")), "{}", rows[2]);
        assert_eq!(rows[3], format!("\u{2502} Tool:    Bash{} \u{2502}", " ".repeat(36 - 13)));
        assert_eq!(rows[4], format!("\u{2502} Action:  List files{} \u{2502}", " ".repeat(36 - 19)));
        assert!(rows[5].starts_with("\u{2502} Permission request sent to team \"pr\u{2026}"), "{}", rows[5]);
        assert_eq!(rows[6], format!("\u{2570}{}\u{256f}", "\u{2500}".repeat(38)));
        assert!(rows.iter().all(|row| bun_width::width(row) == 40), "{rows:#?}");
        let title = &boxed[1].spans[2];
        assert_eq!((title.style.fg, title.style.add_modifier.contains(Modifier::BOLD)), (Some(theme.warning), true));
        assert_eq!(boxed[3].spans[1].style, theme.dim_style());
        let plain = text(&wait_box("Bash", "List files", None, false, &theme, 40));
        assert_eq!(plain[1..], ["Tool:    Bash".to_string(), "Action:  List files".to_string()]);
    }
}
