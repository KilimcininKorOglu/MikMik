use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::super::markdown::Theme;
use super::super::App;
use super::{Ask, INPUT_GRACE};

const UNANSWERED_AFTER: Duration = Duration::from_secs(30);

const SHARE_TITLE: &str = "Can Anthropic look at your session transcript to help us improve Claude Code?";
const SHARE_URL: &str = "https://code.claude.com/docs/en/data-usage#session-quality-surveys";
const COMMAND_WIDTH: usize = 24;
const DESCRIPTION_READ: usize = 1024;
const DESCRIPTION_WIDTH: usize = 160;

pub(super) enum Outcome {
    Stay,
    Pass,
    Typed,
    Answer(&'static str),
}

pub(super) enum Mount {
    Quiet,
    FirstReveal,
    Expired(&'static str),
}

#[derive(Clone, Debug, Default)]
pub(in super::super) struct IdeOnboarding {
    pub ide_type: Option<String>,
    pub installed_version: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in super::super) struct WorkflowAgents {
    pub running: usize,
    pub finished: usize,
    pub rerun: usize,
}

#[derive(Clone, Debug)]
pub(in super::super) struct LeftConfirm {
    pub summary: String,
    pub carry_over: usize,
    pub monitor_park: usize,
    pub workflow_agents: WorkflowAgents,
    in_flight: usize,
    kinds: Vec<String>,
    sel: usize,
}

#[derive(Clone, Debug)]
pub(in super::super) struct PluginOffer {
    pub plugin_id: String,
    pub plugin_name: String,
    pub description: Option<String>,
    pub marketplace: String,
    pub detail: String,
    sel: usize,
    drawn_at: Option<Instant>,
}

#[derive(Clone, Debug, Default)]
pub(in super::super) struct TranscriptShare {
    sel: usize,
    moved_down: bool,
    drawn_at: Option<Instant>,
}

impl PluginOffer {
    pub(super) fn new(plugin_id: String, plugin_name: String, description: Option<String>, marketplace: String, detail: String) -> PluginOffer {
        PluginOffer { plugin_id, plugin_name, description, marketplace, detail, sel: 0, drawn_at: None }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Stopped {
    shells: usize,
    monitors: usize,
    ws_monitors: usize,
    agents: usize,
    workflows: usize,
}

impl Stopped {
    fn total(&self) -> usize {
        self.shells + self.monitors + self.ws_monitors + self.agents + self.workflows
    }

    fn kinds(&self) -> Vec<&'static str> {
        [
            (self.shells, "local_bash"),
            (self.monitors, "monitor"),
            (self.ws_monitors, "monitor_ws"),
            (self.agents, "local_agent"),
            (self.workflows, "local_workflow"),
        ]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(_, kind)| kind)
        .collect()
    }

    fn summary(&self) -> Option<String> {
        let total = self.total();
        if total == 0 {
            return None;
        }
        let count = |count: usize, one: &str, many: &str| if count == 1 { format!("1 {one}") } else { format!("{count} {many}") };
        let only = |count: usize| count == total;
        Some(if only(self.shells + self.monitors) {
            [(self.shells, "shell", "shells"), (self.monitors, "monitor", "monitors")]
                .into_iter()
                .filter(|(count, ..)| *count > 0)
                .map(|(number, one, many)| count(number, one, many))
                .collect::<Vec<_>>()
                .join(", ")
        } else if only(self.ws_monitors) {
            count(total, "monitor", "monitors")
        } else if only(self.agents) {
            count(total, "background agent", "background agents")
        } else if only(self.workflows) {
            count(total, "background dynamic workflow", "background dynamic workflows")
        } else {
            count(total, "background task", "background tasks")
        })
    }
}

impl LeftConfirm {
    pub(in super::super) fn gather(app: &App) -> Option<LeftConfirm> {
        let tasks = app.rt.running_tasks();
        let count = |kind: &str| {
            tasks.iter().filter(|task| task.task_type == kind && !app.rt.observers.is_observer_agent(Some(&task.task_id))).count()
        };
        let shells = crate::tools::bash::background_shell_count();
        let uncarried = crate::tools::bash::uncarried_shell_count();
        let mut agents = count("local_agent");
        if agents == 0 && app.fork.is_some() {
            agents = 1;
        }
        let stopped = Stopped {
            shells: uncarried,
            monitors: count("local_bash").saturating_sub(shells),
            ws_monitors: count("monitor_ws"),
            agents,
            workflows: count("local_workflow"),
        };
        let summary = stopped.summary()?;
        let crons = app.rt.crons.lock().map(|jobs| jobs.len()).unwrap_or(0);
        let carry_over = shells - uncarried + crons;
        let mut kinds: Vec<String> = stopped.kinds().into_iter().map(str::to_string).collect();
        if shells > uncarried {
            kinds.push("local_bash".into());
        }
        if crons > 0 {
            kinds.push("session_cron".into());
        }
        kinds.sort();
        kinds.dedup();
        Some(LeftConfirm {
            summary,
            carry_over,
            monitor_park: 0,
            workflow_agents: WorkflowAgents::default(),
            in_flight: stopped.total() + carry_over,
            kinds,
            sel: 0,
        })
    }

    pub(in super::super) fn abandoned(&self) -> usize {
        self.in_flight - self.carry_over
    }

    #[cfg(test)]
    pub(in super::super) fn for_test(summary: &str, carry_over: usize) -> LeftConfirm {
        LeftConfirm {
            summary: summary.to_string(),
            carry_over,
            monitor_park: 0,
            workflow_agents: WorkflowAgents::default(),
            in_flight: 0,
            kinds: Vec::new(),
            sel: 0,
        }
    }

    fn body(&self) -> String {
        let stopped = if self.summary.is_empty() { String::new() } else { format!("{} will be stopped.", self.summary) };
        let carry = match self.carry_over {
            0 => String::new(),
            1 => "1 task carries over to the background session.".to_string(),
            count => format!("{count} tasks carry over to the background session."),
        };
        [stopped, artifact_replies(self.monitor_park), carry, workflow_restarts(self.workflow_agents)]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

fn plural(count: usize, word: &str) -> String {
    format!("{word}{}", if count == 1 { "" } else { "s" })
}

fn artifact_replies(count: usize) -> String {
    if count == 0 {
        return String::new();
    }
    let which = if count == 1 { "Artifact comments".to_string() } else { format!("comments on {count} Artifacts") };
    format!("Automatic replies to {which} stop when this session moves to the background. Publish again from the background session to turn them back on.")
}

fn workflow_restarts(agents: WorkflowAgents) -> String {
    let WorkflowAgents { running, finished, rerun } = agents;
    if running == 0 {
        return String::new();
    }
    let kept = if finished > 0 {
        format!("; {finished} finished {} {} kept", plural(finished, "subagent"), if finished == 1 { "is" } else { "are" })
    } else {
        String::new()
    };
    let again = if rerun > 0 {
        format!("; {rerun} that finished after a failed one {} again", if rerun == 1 { "runs" } else { "run" })
    } else {
        String::new()
    };
    format!(
        "{running} running workflow {} {} from the beginning{kept}{again}.",
        plural(running, "subagent"),
        if running == 1 { "restarts" } else { "restart" }
    )
}

fn background_label(stops: bool, agents: WorkflowAgents) -> String {
    if stops {
        return "Background anyway (tasks will be stopped)".to_string();
    }
    let restarts = agents.running + agents.rerun;
    if agents.running > 0 {
        return format!(
            "Background anyway ({restarts} {} {})",
            plural(restarts, "subagent"),
            if restarts == 1 { "restarts" } else { "restart" }
        );
    }
    "Background".to_string()
}

pub(super) fn log_left_confirm(confirm: &LeftConfirm, accepted: bool) {
    crate::skills::debug_log_line(&format!(
        "tengu_left_arrow_confirm accepted={accepted} count={} kinds={} carryover_count={} workflow_agent_count={}",
        confirm.in_flight,
        confirm.kinds.join(","),
        confirm.carry_over,
        confirm.workflow_agents.running
    ));
}

pub(super) fn mount(ask: &mut Ask, visible: bool, now: Instant) -> Mount {
    match ask {
        Ask::HeldMessage(peer) => super::held::mount(peer, visible, now),
        Ask::IdeOnboarding(_) if visible => Mount::FirstReveal,
        Ask::LspRecommendation(offer) | Ask::PluginHint(offer) => {
            if !visible {
                offer.drawn_at = None;
                offer.sel = 0;
                return Mount::Quiet;
            }
            let drawn = *offer.drawn_at.get_or_insert(now);
            if now.saturating_duration_since(drawn) < UNANSWERED_AFTER {
                return Mount::Quiet;
            }
            Mount::Expired(if matches!(ask, Ask::LspRecommendation(_)) { "timeout" } else { "no" })
        }
        Ask::TranscriptShare(share) => {
            if visible {
                share.drawn_at.get_or_insert(now);
            } else {
                *share = TranscriptShare::default();
            }
            Mount::Quiet
        }
        Ask::LeftArrowConfirm(confirm) if !visible => {
            confirm.sel = 0;
            Mount::Quiet
        }
        Ask::FullscreenUpsell(_) if visible => {
            super::fullscreen_upsell::impression();
            Mount::Quiet
        }
        Ask::AutoDefaultNudge(nudge) if visible => {
            super::auto_default_nudge::impression(nudge);
            Mount::Quiet
        }
        _ => Mount::Quiet,
    }
}

fn exit_chord(key: &KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c' | 'd' | 'C' | 'D'))
}

fn step(sel: &mut usize, len: usize, down: bool) {
    *sel = if down { (*sel + 1) % len } else { (*sel + len - 1) % len };
}

fn select_key(sel: &mut usize, len: usize, key: &KeyEvent) -> Option<usize> {
    match crate::tui::panel::select_code(key.code) {
        KeyCode::Up | KeyCode::BackTab | KeyCode::Char('k') => step(sel, len, false),
        KeyCode::Down | KeyCode::Tab | KeyCode::Char('j') => step(sel, len, true),
        KeyCode::Char(digit @ '1'..='9') => {
            let index = digit as usize - '1' as usize;
            if index < len {
                *sel = index;
            }
        }
        KeyCode::Enter => return Some(*sel),
        _ => {}
    }
    None
}

const LSP_VALUES: [&str; 4] = ["yes", "no", "never", "disable"];
const HINT_VALUES: [&str; 3] = ["yes", "no", "disable"];
const SHARE_VALUES: [&str; 3] = ["no", "yes", "dont_ask_again"];

pub(super) fn key(ask: &mut Ask, key: KeyEvent, now: Instant) -> Outcome {
    if exit_chord(&key) {
        return Outcome::Pass;
    }
    match ask {
        // `keys: [{action: "confirm:yes", run: onDone}]`, Esc closes.
        Ask::IdeOnboarding(_) => match key.code {
            KeyCode::Enter | KeyCode::Esc => Outcome::Answer("dismissed"),
            _ => Outcome::Stay,
        },
        Ask::LeftArrowConfirm(confirm) => {
            if key.code == KeyCode::Esc {
                return Outcome::Answer("stay");
            }
            match select_key(&mut confirm.sel, 2, &key) {
                Some(0) => Outcome::Answer("confirm"),
                Some(_) => Outcome::Answer("stay"),
                None => Outcome::Stay,
            }
        }
        Ask::LspRecommendation(offer) => offer_key(offer, &LSP_VALUES, &key, now),
        Ask::PluginHint(offer) => offer_key(offer, &HINT_VALUES, &key, now),
        Ask::TranscriptShare(share) => share_key(share, &key, now),
        Ask::CostThreshold => match key.code {
            KeyCode::Enter | KeyCode::Esc => Outcome::Answer("acknowledged"),
            _ => Outcome::Stay,
        },
        Ask::FullscreenUpsell(upsell) => {
            if key.code == KeyCode::Esc {
                return Outcome::Answer("dismiss");
            }
            match select_key(&mut upsell.sel, 2, &key) {
                Some(0) => Outcome::Answer("accept"),
                Some(_) => Outcome::Answer("dismiss"),
                None => Outcome::Stay,
            }
        }
        Ask::AutoDefaultNudge(nudge) => match key.code {
            KeyCode::Esc => Outcome::Answer("decline"),
            KeyCode::Up | KeyCode::BackTab => {
                step(&mut nudge.sel, 2, false);
                Outcome::Stay
            }
            KeyCode::Down | KeyCode::Tab => {
                step(&mut nudge.sel, 2, true);
                Outcome::Stay
            }
            KeyCode::Enter => Outcome::Answer(if nudge.sel == 0 { "accept" } else { "decline" }),
            _ => Outcome::Stay,
        },
        Ask::HeldMessage(peer) => super::held::key(peer, key),
    }
}

fn offer_key(offer: &mut PluginOffer, values: &[&'static str], key: &KeyEvent, now: Instant) -> Outcome {
    let ready = offer.drawn_at.is_some_and(|drawn| now.saturating_duration_since(drawn) >= INPUT_GRACE);
    if !ready {
        return Outcome::Stay;
    }
    if key.code == KeyCode::Esc {
        return Outcome::Answer("no");
    }
    match select_key(&mut offer.sel, values.len(), key) {
        Some(index) => Outcome::Answer(values[index]),
        None => Outcome::Stay,
    }
}

fn share_key(share: &mut TranscriptShare, key: &KeyEvent, now: Instant) -> Outcome {
    let plain = key.modifiers.is_empty();
    let ctrl_only = key.modifiers == KeyModifiers::CONTROL;
    let down = (key.code == KeyCode::Down && plain) || (ctrl_only && key.code == KeyCode::Char('n'));
    let up = (key.code == KeyCode::Up && plain) || (ctrl_only && key.code == KeyCode::Char('p'));
    let grace = share.drawn_at.is_none_or(|drawn| now.saturating_duration_since(drawn) < INPUT_GRACE);
    if down || (up && share.moved_down) || (plain && matches!(key.code, KeyCode::Home | KeyCode::End | KeyCode::PageUp | KeyCode::PageDown)) {
        if grace {
            return Outcome::Stay;
        }
        match key.code {
            KeyCode::Home | KeyCode::PageUp => share.sel = 0,
            KeyCode::End | KeyCode::PageDown => share.sel = SHARE_VALUES.len() - 1,
            _ if down => {
                share.moved_down = true;
                share.sel = (share.sel + 1).min(SHARE_VALUES.len() - 1);
            }
            _ => share.sel = share.sel.saturating_sub(1),
        }
        return Outcome::Stay;
    }
    match key.code {
        KeyCode::Enter if plain => {
            if grace {
                Outcome::Stay
            } else {
                Outcome::Answer(SHARE_VALUES[share.sel])
            }
        }
        KeyCode::Esc if plain => {
            if grace {
                Outcome::Stay
            } else {
                Outcome::Answer("dismissed")
            }
        }
        KeyCode::Char(ch) if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) && !ch.is_control() => {
            Outcome::Typed
        }
        _ => Outcome::Answer("keys_taken"),
    }
}

pub(super) fn wrap_spans(parts: &[(String, Style)], width: usize) -> Vec<Vec<Span<'static>>> {
    let width = width.max(1);
    let mut rows: Vec<Vec<Span<'static>>> = vec![Vec::new()];
    let mut used = 0usize;
    for (text, style) in parts {
        for (index, word) in text.split(' ').enumerate() {
            if index > 0 {
                if used + 1 <= width && used > 0 {
                    rows.last_mut().expect("a row").push(Span::raw(" "));
                    used += 1;
                }
            }
            if word.is_empty() {
                continue;
            }
            let len = word.chars().count();
            if used > 0 && used + len > width {
                if let Some(last) = rows.last_mut() {
                    if last.last().is_some_and(|span| span.content == " ") {
                        last.pop();
                    }
                }
                rows.push(Vec::new());
                used = 0;
            }
            rows.last_mut().expect("a row").push(Span::styled(word.to_string(), *style));
            used += len;
        }
    }
    rows
}

pub(super) fn indented(indent: &str, rows: Vec<Vec<Span<'static>>>) -> Vec<Line<'static>> {
    rows.into_iter()
        .map(|mut row| {
            row.insert(0, Span::raw(indent.to_string()));
            Line::from(row)
        })
        .collect()
}

pub(super) fn truncate(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    let mut cut: String = text.chars().take(width.saturating_sub(1)).collect();
    cut.push('\u{2026}');
    cut
}

fn shown(value: &str, fallback: &str) -> String {
    let clean: String = value.chars().filter(|ch| !ch.is_control()).collect();
    if clean.trim().is_empty() {
        fallback.to_string()
    } else {
        clean
    }
}

pub(super) fn description_line(text: &str) -> String {
    let read: String = text.chars().take(DESCRIPTION_READ).collect();
    let cut = read.chars().count() < text.chars().count();
    let collapsed = read.split_whitespace().collect::<Vec<_>>().join(" ");
    let clean: String = collapsed.chars().filter(|ch| !ch.is_control()).collect();
    let clean = clean.trim_end().to_string();
    if clean.is_empty() {
        return String::new();
    }
    truncate(&if cut { format!("{clean}\u{2026}") } else { clean }, DESCRIPTION_WIDTH)
}

pub(super) fn option_rows(labels: &[&str], sel: usize, numbered: bool, indent: &str, enabled: bool, theme: &Theme) -> Vec<Line<'static>> {
    let accent = Style::default().fg(theme.suggestion);
    let dim = theme.dim_style();
    labels
        .iter()
        .enumerate()
        .map(|(index, label)| {
            let focused = index == sel && enabled;
            let mut row = vec![
                Span::raw(indent.to_string()),
                Span::styled(if focused { "\u{276f}" } else { " " }, if focused { accent } else { Style::default() }),
                Span::raw(" "),
            ];
            if numbered {
                row.push(Span::styled(format!("{}.", index + 1), dim));
                row.push(Span::raw(" "));
            }
            let style = if !enabled { dim } else if focused { accent } else { Style::default() };
            row.push(Span::styled(label.to_string(), style));
            let mut line = [Line::from(row)];
            if enabled {
                let (code, count) = if index >= sel { (KeyCode::Down, index - sel) } else { (KeyCode::Up, sel - index) };
                let mut keys = super::super::hit::presses(code, count);
                keys.push(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
                super::super::hit::tag_rows(&mut line, &super::super::hit::Target::option("ask-queue", keys), indent.len(), 0);
            }
            let [line] = line;
            line
        })
        .collect()
}

fn dialog(
    title: Vec<(String, Style)>,
    subtitle: Option<String>,
    children: Vec<Vec<Line<'static>>>,
    guide: String,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let accent = Style::default().fg(theme.suggestion);
    let dim = theme.dim_style();
    let room = width.saturating_sub(4).max(1);
    let mut out = vec![Line::from(Span::styled("\u{2500}".repeat(width.max(1)), accent))];
    out.extend(indented("  ", wrap_spans(&title, room)));
    if let Some(subtitle) = subtitle {
        out.extend(indented("  ", wrap_spans(&[(subtitle, dim)], room)));
    }
    for child in children {
        out.push(Line::default());
        out.extend(child);
    }
    out.push(Line::default());
    out.push(Line::from(vec![Span::raw("  "), Span::styled(guide, dim.add_modifier(Modifier::ITALIC))]));
    out
}

pub(super) fn lines(ask: &Ask, width: usize, theme: &Theme, now: Instant) -> Vec<Line<'static>> {
    match ask {
        Ask::IdeOnboarding(onboarding) => ide_lines(onboarding, width, theme, super::ide::platform()),
        Ask::LeftArrowConfirm(confirm) => left_lines(confirm, width, theme),
        Ask::LspRecommendation(offer) => offer_lines(offer, true, width, theme, now),
        Ask::PluginHint(offer) => offer_lines(offer, false, width, theme, now),
        Ask::TranscriptShare(share) => share_lines(share, width, theme),
        Ask::CostThreshold => cost_lines(width, theme),
        Ask::HeldMessage(peer) => super::held::lines(peer, width, theme),
        Ask::FullscreenUpsell(upsell) => super::fullscreen_upsell::lines(upsell, width, theme, |title, children| {
            dialog(title, None, children, crate::keybindings::confirm_guide(), width, theme)
        }),
        Ask::AutoDefaultNudge(nudge) => super::auto_default_nudge::lines(nudge, width, theme),
    }
}

fn ide_lines(onboarding: &IdeOnboarding, width: usize, theme: &Theme, platform: super::ide::Platform) -> Vec<Line<'static>> {
    let ide = onboarding.ide_type.as_deref();
    let name = super::ide::display_name(ide);
    let jetbrains = super::ide::is_jetbrains(ide);
    let vscode_on_windows = super::ide::is_vscode(ide) && matches!(platform, super::ide::Platform::Windows | super::ide::Platform::Wsl);
    let mac = platform == super::ide::Platform::Mac;
    let open = if mac { "Cmd+Esc" } else if vscode_on_windows { "Alt+Y" } else { "Ctrl+Esc" };
    let reference = if mac { "Cmd+Option+K" } else { "Ctrl+Alt+K" };
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let title = vec![
        ("\u{273b} ".to_string(), bold.fg(theme.accent)),
        (format!("Welcome to Claude Code for {name}"), bold),
    ];
    let subtitle = onboarding
        .installed_version
        .as_ref()
        .map(|version| format!("installed {} v{version}", if jetbrains { "plugin" } else { "extension" }));
    let room = width.saturating_sub(6).max(1);
    let plain = Style::default();
    let dim = theme.dim_style();
    let suggestion = Style::default().fg(theme.suggestion);
    let bullet = |parts: Vec<(String, Style)>| -> Vec<Line<'static>> {
        wrap_spans(&parts, room)
            .into_iter()
            .enumerate()
            .map(|(index, mut row)| {
                row.insert(0, Span::raw(if index == 0 { "  \u{25cf} " } else { "    " }));
                Line::from(row)
            })
            .collect()
    };
    let children = vec![
        bullet(vec![
            ("Claude has context of ".into(), plain),
            ("\u{29c9} open files".into(), suggestion),
            (" and ".into(), plain),
            ("\u{29c9} selected lines".into(), suggestion),
        ]),
        bullet(vec![
            ("Review Claude Code's changes ".into(), plain),
            ("+11".into(), Style::default().fg(theme.diff_added_fg)),
            (" ".into(), plain),
            ("-22".into(), Style::default().fg(theme.diff_removed_fg)),
            (" in the comfort of your IDE".into(), plain),
        ]),
        bullet(vec![
            (open.into(), plain),
            (format!("{} to open Claude Code", if vscode_on_windows { " in the editor" } else { "" }), dim),
        ]),
        bullet(vec![(reference.into(), plain), (" to reference files or lines in your input".into(), dim)]),
    ];
    let guide = crate::keybindings::byline(&[
        crate::keybindings::key_hint("enter", "continue"),
        crate::keybindings::hint("confirm:no", "Confirmation", "Esc", "close"),
    ]);
    dialog(title, subtitle, children, guide, width, theme)
}

fn left_lines(confirm: &LeftConfirm, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let accent = Style::default().fg(theme.suggestion).add_modifier(Modifier::BOLD);
    let body = confirm.body();
    let mut children = Vec::new();
    if !body.is_empty() {
        children.push(indented("  ", wrap_spans(&[(body, Style::default())], width.saturating_sub(4))));
    }
    let yes = background_label(!confirm.summary.is_empty(), confirm.workflow_agents);
    children.push(option_rows(&[&yes, "Stay"], confirm.sel, true, "  ", true, theme));
    dialog(vec![("Background this session?".into(), accent)], None, children, crate::keybindings::confirm_guide(), width, theme)
}

fn offer_lines(offer: &PluginOffer, lsp: bool, width: usize, theme: &Theme, now: Instant) -> Vec<Line<'static>> {
    let accent = Style::default().fg(theme.suggestion);
    let dim = theme.dim_style();
    let room = width.saturating_sub(6).max(1);
    let mut out = vec![
        Line::from(Span::styled("\u{2500}".repeat(width.max(1)), accent)),
        Line::from(vec![
            Span::raw(" "),
            Span::styled(if lsp { "LSP plugin recommendation" } else { "Plugin recommendation" }, accent.add_modifier(Modifier::BOLD)),
        ]),
        Line::default(),
    ];
    let intro: Vec<(String, Style)> = if lsp {
        vec![("LSP provides code intelligence like go-to-definition and error checking".into(), dim)]
    } else {
        let command = truncate(&shown(&offer.detail, "(unnamed command)"), COMMAND_WIDTH);
        vec![("The ".into(), dim), (command, dim.add_modifier(Modifier::BOLD)), (" command suggests installing a plugin.".into(), dim)]
    };
    if lsp {
        out.extend(indented("   ", wrap_spans(&intro, room)));
    } else {
        let text: String = intro.iter().map(|(text, _)| text.as_str()).collect();
        if text.chars().count() <= room {
            out.push(Line::from(std::iter::once(Span::raw("   ")).chain(intro.into_iter().map(|(text, style)| Span::styled(text, style))).collect::<Vec<_>>()));
        } else {
            out.push(Line::from(vec![Span::raw("   "), Span::styled(truncate(&text, room), dim)]));
        }
    }
    out.push(Line::default());
    let identity = |label: &str, value: String| -> Line<'static> {
        let value = truncate(&format!(" {value}"), room.saturating_sub(label.chars().count()));
        Line::from(vec![Span::raw("   "), Span::styled(label.to_string(), dim), Span::raw(value)])
    };
    out.push(identity("Plugin:", shown(&offer.plugin_name, "(unnamed plugin)")));
    out.push(identity("Marketplace:", shown(&offer.marketplace, "(unnamed marketplace)")));
    if lsp {
        out.push(identity("Triggered by:", format!("{} files", shown(&offer.detail, "(unnamed extension)"))));
    }
    if let Some(description) = offer.description.as_deref().map(description_line).filter(|text| !text.is_empty()) {
        let value = truncate(&format!(" {description}"), room.saturating_sub("Description:".len()));
        out.push(Line::from(vec![Span::raw("   "), Span::styled("Description:", dim), Span::styled(value, dim)]));
    }
    out.push(Line::default());
    out.extend(indented("   ", wrap_spans(&[("Plugins can run code on your computer, with access to your files and shell.".into(), dim)], room)));
    let question = if lsp { "Install this LSP plugin?" } else { "Would you like to install it?" };
    out.extend(indented("   ", wrap_spans(&[(question.into(), Style::default())], room)));
    let labels: &[&str] = if lsp {
        &["Yes, install", "Not now", "Never for this plugin", "Disable all LSP recommendations"]
    } else {
        &["Yes, install", "No", "No, and don't show plugin installation hints again"]
    };
    let enabled = offer.drawn_at.is_some_and(|drawn| now.saturating_duration_since(drawn) >= INPUT_GRACE);
    out.extend(option_rows(labels, offer.sel, true, "   ", enabled, theme));
    out.push(Line::default());
    out
}

fn share_lines(share: &TranscriptShare, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let accent = Style::default().fg(theme.suggestion).add_modifier(Modifier::BOLD);
    let dim = theme.dim_style();
    let learn = indented("  ", wrap_spans(&[(format!("Learn more: {SHARE_URL}"), dim)], width.saturating_sub(4)));
    let options = option_rows(&["No", "Yes", "Don't ask again"], share.sel, false, "  ", true, theme);
    let guide = crate::keybindings::byline(&[
        crate::keybindings::key_hint("enter", "confirm"),
        crate::keybindings::hint("confirm:no", "Confirmation", "Esc", "close"),
    ]);
    dialog(vec![(SHARE_TITLE.into(), accent)], None, vec![learn, options], guide, width, theme)
}

pub(super) const COST_DOCS_URL: &str = "https://code.claude.com/docs/en/costs";
pub(super) const COST_TITLE: &str = "You've spent an estimated $5 on the Anthropic API this session.";

fn cost_lines(width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let accent = Style::default().fg(theme.suggestion).add_modifier(Modifier::BOLD);
    let room = width.saturating_sub(4).max(1);
    let mut learn = indented("  ", wrap_spans(&[("Learn more about how to monitor your spending:".into(), Style::default())], room));
    learn.extend(indented("  ", wrap_spans(&[(COST_DOCS_URL.into(), Style::default())], room)));
    let options = option_rows(&["Got it, thanks!"], 0, true, "  ", true, theme);
    dialog(vec![(COST_TITLE.into(), accent)], None, vec![learn, options], crate::keybindings::confirm_guide(), width, theme)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: &[Line<'_>]) -> Vec<String> {
        lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>()).collect()
    }

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn theme() -> Theme {
        Theme::for_name("dark")
    }

    fn offer(lsp: bool) -> PluginOffer {
        let detail = if lsp { ".rs" } else { "mytool" };
        PluginOffer::new("rust-lsp@claude-plugins-official".into(), "rust-lsp".into(), Some("Rust   language\nserver".into()), "claude-plugins-official".into(), detail.into())
    }

    #[test]
    fn the_left_confirmation_names_what_stops_and_what_carries() {
        let confirm = LeftConfirm::for_test("2 background agents", 1);
        let rows = text(&left_lines(&confirm, 120, &theme()));
        assert_eq!(rows[1], "  Background this session?");
        assert_eq!(rows[3], "  2 background agents will be stopped. 1 task carries over to the background session.");
        assert_eq!(rows[5], "  \u{276f} 1. Background anyway (tasks will be stopped)");
        assert_eq!(rows[6], "    2. Stay");
        let mut ask = Ask::LeftArrowConfirm(confirm);
        let now = Instant::now();
        assert!(matches!(key(&mut ask, press(KeyCode::Enter), now), Outcome::Answer("confirm")));
        assert!(matches!(key(&mut ask, press(KeyCode::Down), now), Outcome::Stay));
        assert!(matches!(key(&mut ask, press(KeyCode::Enter), now), Outcome::Answer("stay")));
        assert!(matches!(key(&mut ask, press(KeyCode::Esc), now), Outcome::Answer("stay")));
    }

    #[test]
    fn the_left_confirmation_wording_follows_the_counts() {
        let mut confirm = LeftConfirm::for_test("", 3);
        confirm.workflow_agents = WorkflowAgents { running: 1, finished: 2, rerun: 1 };
        assert_eq!(
            confirm.body(),
            "3 tasks carry over to the background session. 1 running workflow subagent restarts from the beginning; 2 finished subagents are kept; 1 that finished after a failed one runs again."
        );
        assert_eq!(background_label(false, confirm.workflow_agents), "Background anyway (2 subagents restart)");
        assert_eq!(background_label(false, WorkflowAgents::default()), "Background");
        assert_eq!(artifact_replies(2), "Automatic replies to comments on 2 Artifacts stop when this session moves to the background. Publish again from the background session to turn them back on.");
    }

    #[test]
    fn the_ide_welcome_draws_its_tips_and_closes_on_enter_or_esc() {
        let onboarding = IdeOnboarding { ide_type: Some("pycharm".into()), installed_version: Some("0.1.9".into()) };
        let rows = text(&ide_lines(&onboarding, 100, &theme(), super::super::ide::Platform::Mac));
        assert_eq!(rows[1], "  \u{273b} Welcome to Claude Code for PyCharm");
        assert_eq!(rows[2], "  installed plugin v0.1.9");
        assert!(rows.contains(&"  \u{25cf} Claude has context of \u{29c9} open files and \u{29c9} selected lines".to_string()));
        assert!(rows.contains(&"  \u{25cf} Cmd+Esc to open Claude Code".to_string()));
        assert!(rows.contains(&"  \u{25cf} Cmd+Option+K to reference files or lines in your input".to_string()));
        let linux = text(&ide_lines(&IdeOnboarding { ide_type: Some("cursor".into()), installed_version: None }, 100, &theme(), super::super::ide::Platform::Wsl));
        assert_eq!(linux[1], "  \u{273b} Welcome to Claude Code for Cursor");
        assert!(linux.contains(&"  \u{25cf} Alt+Y in the editor to open Claude Code".to_string()));
        let mut ask = Ask::IdeOnboarding(onboarding);
        assert!(matches!(key(&mut ask, press(KeyCode::Char('x')), Instant::now()), Outcome::Stay));
        assert!(matches!(key(&mut ask, press(KeyCode::Esc), Instant::now()), Outcome::Answer("dismissed")));
        assert!(matches!(key(&mut ask, KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL), Instant::now()), Outcome::Pass));
    }

    #[test]
    fn a_recommendation_waits_out_its_grace_then_answers_and_times_out() {
        let start = Instant::now();
        let mut ask = Ask::LspRecommendation(offer(true));
        assert!(matches!(mount(&mut ask, true, start), Mount::Quiet));
        assert!(matches!(key(&mut ask, press(KeyCode::Enter), start + Duration::from_millis(100)), Outcome::Stay));
        let later = start + Duration::from_millis(300);
        assert!(matches!(key(&mut ask, press(KeyCode::Down), later), Outcome::Stay));
        assert!(matches!(key(&mut ask, press(KeyCode::Down), later), Outcome::Stay));
        assert!(matches!(key(&mut ask, press(KeyCode::Enter), later), Outcome::Answer("never")));
        assert!(matches!(key(&mut ask, press(KeyCode::Esc), later), Outcome::Answer("no")));
        assert!(matches!(mount(&mut ask, true, start + UNANSWERED_AFTER), Mount::Expired("timeout")));
        let mut hint = Ask::PluginHint(offer(false));
        mount(&mut hint, true, start);
        assert!(matches!(key(&mut hint, press(KeyCode::Char('3')), later), Outcome::Stay));
        assert!(matches!(key(&mut hint, press(KeyCode::Enter), later), Outcome::Answer("disable")));
        assert!(matches!(mount(&mut hint, true, start + UNANSWERED_AFTER), Mount::Expired("no")));
        assert!(matches!(mount(&mut hint, false, start + UNANSWERED_AFTER), Mount::Quiet));
        assert!(matches!(mount(&mut hint, true, start + UNANSWERED_AFTER), Mount::Quiet));
    }

    #[test]
    fn the_recommendation_panels_draw_the_plugin_and_its_question() {
        let start = Instant::now();
        let mut lsp = offer(true);
        lsp.drawn_at = Some(start);
        let rows = text(&offer_lines(&lsp, true, 100, &theme(), start + Duration::from_secs(1)));
        assert_eq!(rows[1], " LSP plugin recommendation");
        assert_eq!(rows[3], "   LSP provides code intelligence like go-to-definition and error checking");
        assert_eq!(rows[5], "   Plugin: rust-lsp");
        assert_eq!(rows[6], "   Marketplace: claude-plugins-official");
        assert_eq!(rows[7], "   Triggered by: .rs files");
        assert_eq!(rows[8], "   Description: Rust language server");
        assert_eq!(rows[10], "   Plugins can run code on your computer, with access to your files and shell.");
        assert_eq!(rows[11], "   Install this LSP plugin?");
        assert_eq!(rows[12], "   \u{276f} 1. Yes, install");
        assert_eq!(rows[15], "     4. Disable all LSP recommendations");
        let hint = offer(false);
        let rows = text(&offer_lines(&hint, false, 100, &theme(), start));
        assert_eq!(rows[1], " Plugin recommendation");
        assert_eq!(rows[3], "   The mytool command suggests installing a plugin.");
        assert!(rows.contains(&"   Would you like to install it?".to_string()));
        assert!(rows.contains(&"     3. No, and don't show plugin installation hints again".to_string()));
    }

    #[test]
    fn the_transcript_question_answers_and_gives_way_to_typing() {
        let start = Instant::now();
        let mut ask = Ask::TranscriptShare(TranscriptShare::default());
        mount(&mut ask, true, start);
        let rows = text(&lines(&ask, 100, &theme(), start));
        assert_eq!(rows[1], format!("  {SHARE_TITLE}"));
        assert_eq!(rows[3], format!("  Learn more: {SHARE_URL}"));
        assert_eq!(rows[5], "  \u{276f} No");
        assert_eq!(rows[6], "    Yes");
        let later = start + Duration::from_millis(300);
        assert!(matches!(key(&mut ask, press(KeyCode::Up), later), Outcome::Answer("keys_taken")));
        assert!(matches!(key(&mut ask, press(KeyCode::Down), later), Outcome::Stay));
        assert!(matches!(key(&mut ask, press(KeyCode::Up), later), Outcome::Stay));
        assert!(matches!(key(&mut ask, press(KeyCode::Down), later), Outcome::Stay));
        assert!(matches!(key(&mut ask, press(KeyCode::Enter), later), Outcome::Answer("yes")));
        assert!(matches!(key(&mut ask, press(KeyCode::End), later), Outcome::Stay));
        assert!(matches!(key(&mut ask, press(KeyCode::Enter), later), Outcome::Answer("dont_ask_again")));
        assert!(matches!(key(&mut ask, press(KeyCode::Esc), later), Outcome::Answer("dismissed")));
        assert!(matches!(key(&mut ask, press(KeyCode::Char('y')), later), Outcome::Typed));
        assert!(matches!(key(&mut ask, press(KeyCode::Left), later), Outcome::Answer("keys_taken")));
        assert!(matches!(key(&mut ask, press(KeyCode::Enter), start + Duration::from_millis(100)), Outcome::Stay));
    }

    #[test]
    fn descriptions_fold_onto_one_short_line() {
        assert_eq!(description_line("a\n\tb   c"), "a b c");
        assert_eq!(description_line(&"x".repeat(200)).chars().count(), DESCRIPTION_WIDTH);
    }

    #[test]
    fn stopped_work_is_summed_up_by_kind() {
        assert_eq!(Stopped::default().summary(), None);
        assert_eq!(Stopped { shells: 2, monitors: 1, ..Default::default() }.summary().as_deref(), Some("2 shells, 1 monitor"));
        assert_eq!(Stopped { agents: 1, ..Default::default() }.summary().as_deref(), Some("1 background agent"));
        assert_eq!(Stopped { workflows: 2, ..Default::default() }.summary().as_deref(), Some("2 background dynamic workflows"));
        assert_eq!(Stopped { agents: 1, shells: 2, ..Default::default() }.summary().as_deref(), Some("3 background tasks"));
    }

    #[test]
    fn the_cost_dialog_links_the_docs_and_any_answer_acknowledges() {
        let rows = text(&cost_lines(100, &theme()));
        assert_eq!(rows[1], "  You've spent an estimated $5 on the Anthropic API this session.");
        assert_eq!(rows[3], "  Learn more about how to monitor your spending:");
        assert_eq!(rows[4], "  https://code.claude.com/docs/en/costs");
        assert_eq!(rows[6], "  \u{276f} 1. Got it, thanks!");
        let mut ask = Ask::CostThreshold;
        let now = Instant::now();
        assert!(matches!(key(&mut ask, press(KeyCode::Esc), now), Outcome::Answer("acknowledged")));
        assert!(matches!(key(&mut ask, press(KeyCode::Enter), now), Outcome::Answer("acknowledged")));
        assert!(matches!(key(&mut ask, press(KeyCode::Char('x')), now), Outcome::Stay));
    }

    #[test]
    fn a_full_width_digit_focuses_its_row() {
        let mut ask = Ask::LeftArrowConfirm(LeftConfirm::for_test("2 background agents", 1));
        let now = Instant::now();
        assert!(matches!(key(&mut ask, press(KeyCode::Char('\u{ff12}')), now), Outcome::Stay));
        let Ask::LeftArrowConfirm(confirm) = &ask else { unreachable!() };
        let rows = text(&left_lines(confirm, 120, &theme()));
        assert_eq!(rows[6], "  \u{276f} 2. Stay");
        assert!(matches!(key(&mut ask, press(KeyCode::Char('\u{3000}')), now), Outcome::Stay));
        assert!(matches!(key(&mut ask, press(KeyCode::Enter), now), Outcome::Answer("stay")));
    }
}
