use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;

use super::markdown::Theme;
use super::{truncate_width, App};
use crate::keybindings as kb;
use crate::tools::tasks::{self, Status, Task};

const RESET_DELAY: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_secs(5);
const RECENT: Duration = Duration::from_secs(30);

type Completions = RefCell<Option<HashMap<String, Option<Instant>>>>;

pub(super) struct Panel {
    expanded: bool,
    latest: Option<Vec<Task>>,
    hidden: bool,
    list_id: Option<String>,
    fetched_at: Option<Instant>,
    generation: u64,
    expand_requests: u64,
    reset: Option<(String, Instant)>,
    rows: u16,
    above_prompt: Completions,
    under_spinner: Completions,
}

impl Panel {
    pub(super) fn load() -> Self {
        Self {
            expanded: persisted_expanded(),
            latest: None,
            hidden: false,
            list_id: None,
            fetched_at: None,
            generation: tasks::generation(),
            expand_requests: tasks::expand_requests(),
            reset: None,
            rows: 24,
            above_prompt: RefCell::new(None),
            under_spinner: RefCell::new(None),
        }
    }
}

fn persisted_expanded() -> bool {
    crate::config::read_global_root().get("showExpandedTodos").and_then(Value::as_bool) == Some(true)
}

fn set_expanded(app: &mut App, on: bool) {
    if app.tasks.expanded == on {
        return;
    }
    app.tasks.expanded = on;
    if persisted_expanded() != on {
        crate::config::set_global_path(&["showExpandedTodos"], Some(Value::Bool(on)));
    }
}

fn set_hidden(app: &mut App, hidden: bool) {
    let was = app.tasks.hidden;
    app.tasks.hidden = hidden;
    if hidden && !was {
        set_expanded(app, false);
    }
}

pub(super) fn toggle(app: &mut App) {
    let on = !app.tasks.expanded;
    set_expanded(app, on);
}

fn snapshot(app: &App) -> Option<&[Task]> {
    if !tasks::enabled(&app.model) || app.tasks.hidden {
        return None;
    }
    app.tasks.latest.as_deref()
}

pub(super) fn service(app: &mut App) {
    if let Ok((_, rows)) = crossterm::terminal::size() {
        app.tasks.rows = rows;
    }
    let requests = tasks::expand_requests();
    if requests != app.tasks.expand_requests {
        app.tasks.expand_requests = requests;
        super::frame_clock::changed();
        set_expanded(app, true);
    }
    if tasks::enabled(&app.model) {
        fetch(app);
    }
    let shown = snapshot(app).is_some_and(|list| !list.is_empty()) && app.tasks.expanded;
    if !(shown && above_prompt(app)) {
        app.tasks.above_prompt.replace(None);
    }
    if !(shown && app.working_row_shown() && !app.expand) {
        app.tasks.under_spinner.replace(None);
    }
}

fn fetch(app: &mut App) {
    let now = Instant::now();
    let list = tasks::list_id(&app.rt);
    if let Some((armed, _)) = app.tasks.reset.clone().filter(|(_, at)| now >= *at) {
        app.tasks.reset = None;
        super::frame_clock::changed();
        if armed == list && all_completed(&list) && tasks::reset_if_all_completed(&list) {
            app.tasks.latest = Some(Vec::new());
            set_hidden(app, true);
        }
    }
    let generation = tasks::generation();
    let open = app.tasks.latest.as_ref().is_some_and(|tasks| tasks.iter().any(|task| task.status != Status::Completed));
    let due = app.tasks.list_id.as_deref() != Some(list.as_str())
        || app.tasks.generation != generation
        || app.tasks.fetched_at.is_none_or(|at| open && now.duration_since(at) >= POLL);
    if !due {
        return;
    }
    app.tasks.list_id = Some(list.clone());
    app.tasks.generation = generation;
    app.tasks.fetched_at = Some(now);
    let read: Vec<Task> = tasks::read_all(&list).into_iter().filter(|task| !task.internal).collect();
    let open = read.iter().any(|task| task.status != Status::Completed);
    let empty = read.is_empty();
    if app.tasks.latest.as_ref() != Some(&read) {
        app.tasks.latest = Some(read);
        super::frame_clock::changed();
    }
    if open || empty {
        set_hidden(app, empty);
        app.tasks.reset = None;
    } else if app.tasks.reset.is_none() && !app.tasks.hidden {
        app.tasks.reset = Some((list, now + RESET_DELAY));
    }
}

fn all_completed(list: &str) -> bool {
    let all = tasks::read_all(list);
    !all.is_empty() && all.iter().all(|task| task.status == Status::Completed)
}

fn above_prompt(app: &App) -> bool {
    !app.streaming && !app.expand
}

pub(super) fn prompt_lines(app: &App, width: u16) -> Vec<Line<'static>> {
    let Some(list) = snapshot(app).filter(|list| !list.is_empty() && app.tasks.expanded && above_prompt(app)) else {
        return Vec::new();
    };
    let theme = &app.theme;
    let dim = theme.dim_style();
    let bold = dim.add_modifier(Modifier::BOLD);
    let done = list.iter().filter(|task| task.status == Status::Completed).count();
    let pending = list.iter().filter(|task| task.status == Status::Pending).count();
    let running = list.len() - done - pending;
    let mut header = vec![
        Span::raw("  "),
        Span::styled(list.len().to_string(), bold),
        Span::styled(" tasks (", dim),
        Span::styled(done.to_string(), bold),
        Span::styled(" done, ", dim),
    ];
    if running > 0 {
        header.push(Span::styled(running.to_string(), bold));
        header.push(Span::styled(" in progress, ", dim));
    }
    header.push(Span::styled(pending.to_string(), bold));
    header.push(Span::styled(" open)", dim));
    let mut lines = vec![Line::from(header)];
    for mut line in list_lines(&app.tasks.above_prompt, list, width as usize, app.tasks.rows, theme) {
        line.spans.insert(0, Span::raw("  "));
        lines.push(line);
    }
    lines.push(Line::default());
    lines
}

pub(super) fn spinner_lines(app: &App, width: u16) -> Option<Vec<Line<'static>>> {
    let list = snapshot(app)?;
    let dim = app.theme.dim_style();
    let gutter = |index: usize| Span::styled(if index == 0 { "  \u{23bf} \u{a0}" } else { "     " }, dim);
    if app.tasks.expanded && !list.is_empty() {
        let rows = list_lines(&app.tasks.under_spinner, list, width as usize, app.tasks.rows, &app.theme);
        if rows.is_empty() {
            return Some(vec![Line::from(gutter(0))]);
        }
        return Some(
            rows.into_iter()
                .enumerate()
                .map(|(index, mut line)| {
                    line.spans.insert(0, gutter(index));
                    line
                })
                .collect(),
        );
    }
    let next = next_task(list)?;
    let text = truncate_width(&format!("Next: {}", collapse(&next.subject)), (width as usize).saturating_sub(5));
    Some(vec![Line::from(vec![gutter(0), Span::styled(text, dim)])])
}

pub(super) fn spinner_message(app: &App, width: u16) -> Option<String> {
    let task = snapshot(app)?.iter().find(|task| task.status == Status::InProgress)?;
    let text = [task.active_form.as_deref(), Some(task.subject.as_str())]
        .into_iter()
        .flatten()
        .map(collapse)
        .find(|text| !text.is_empty())?;
    Some(truncate_width(&text, 40.max((width as usize).saturating_sub(8))))
}

pub(super) fn footer_hint(app: &App) -> Option<String> {
    snapshot(app).filter(|list| !list.is_empty())?;
    let chord = kb::shortcut("app:toggleTodos", "Global", "ctrl+t");
    if chord.is_empty() {
        return None;
    }
    let action = if app.tasks.expanded { "hide tasks" } else { "show tasks" };
    Some(format!("{} to {action}", chord.to_lowercase()))
}

fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn next_task(list: &[Task]) -> Option<&Task> {
    let open: HashSet<&str> = list.iter().filter(|task| task.status != Status::Completed).map(|task| task.id.as_str()).collect();
    let mut pending = list.iter().filter(|task| task.status == Status::Pending);
    let first = pending.clone().next()?;
    Some(pending.find(|task| !task.blocked_by.iter().any(|id| open.contains(id.as_str()))).unwrap_or(first))
}

fn leading_int(text: &str) -> Option<i64> {
    let text = text.trim_start();
    let (sign, digits) = match text.strip_prefix('-') {
        Some(rest) => (-1, rest),
        None => (1, text.strip_prefix('+').unwrap_or(text)),
    };
    let digits: String = digits.chars().take_while(char::is_ascii_digit).collect();
    digits.parse::<i64>().ok().map(|value| sign * value)
}

fn by_id(a: &Task, b: &Task) -> std::cmp::Ordering {
    match (leading_int(&a.id), leading_int(&b.id)) {
        (Some(x), Some(y)) => x.cmp(&y),
        _ => a.id.cmp(&b.id),
    }
}

fn list_lines(mount: &Completions, list: &[Task], columns: usize, rows: u16, theme: &Theme) -> Vec<Line<'static>> {
    let budget = if rows <= 10 { 0 } else { 5.min(3.max((rows as usize).saturating_sub(14))) };
    let now = Instant::now();
    let mut mounted = mount.borrow_mut();
    let seen = mounted.get_or_insert_with(|| {
        list.iter()
            .filter(|task| task.status == Status::Completed)
            .map(|task| (task.id.clone(), None))
            .collect()
    });
    let completed: HashSet<&str> = list.iter().filter(|task| task.status == Status::Completed).map(|task| task.id.as_str()).collect();
    for id in &completed {
        seen.entry((*id).to_string()).or_insert(Some(now));
    }
    seen.retain(|id, _| completed.contains(id.as_str()));
    let open: HashSet<&str> = list.iter().filter(|task| task.status != Status::Completed).map(|task| task.id.as_str()).collect();
    let blocked = |task: &Task| task.blocked_by.iter().any(|id| open.contains(id.as_str()));
    let (shown, rest): (Vec<&Task>, Vec<&Task>) = if list.len() > budget {
        let recent = |task: &&Task| seen.get(&task.id).copied().flatten().is_some_and(|at| now.duration_since(at) < RECENT);
        let with = |status: Status| {
            let mut out: Vec<&Task> = list.iter().filter(|task| task.status == status).collect();
            out.sort_by(|a, b| by_id(a, b));
            out
        };
        let (fresh, stale): (Vec<&Task>, Vec<&Task>) = with(Status::Completed).into_iter().partition(recent);
        let mut pending = with(Status::Pending);
        pending.sort_by(|a, b| blocked(*a).cmp(&blocked(*b)).then_with(|| by_id(a, b)));
        let mut ordered: Vec<&Task> = fresh;
        ordered.extend(with(Status::InProgress));
        ordered.extend(pending);
        ordered.extend(stale);
        let rest = ordered.split_off(budget.min(ordered.len()));
        (ordered, rest)
    } else {
        let mut all: Vec<&Task> = list.iter().collect();
        all.sort_by(|a, b| by_id(a, b));
        (all, Vec::new())
    };
    let mut lines: Vec<Line<'static>> = shown.iter().map(|task| row(task, &open, columns, theme)).collect();
    if budget > 0 && !rest.is_empty() {
        let count = |status: Status| rest.iter().filter(|task| task.status == status).count();
        let parts: Vec<String> = [
            (count(Status::InProgress), "in progress"),
            (count(Status::Pending), "pending"),
            (count(Status::Completed), "completed"),
        ]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, label)| format!("{count} {label}"))
        .collect();
        lines.push(Line::from(Span::styled(format!(" \u{2026} +{}", parts.join(", ")), theme.dim_style())));
    }
    lines
}

fn row(task: &Task, open: &HashSet<&str>, columns: usize, theme: &Theme) -> Line<'static> {
    let (glyph, color) = match task.status {
        Status::Completed => ("\u{2714}", Some(theme.success)),
        Status::InProgress => ("\u{25fc}", Some(theme.accent)),
        Status::Pending => ("\u{25fb}", None),
    };
    let mut blockers: Vec<&String> = task.blocked_by.iter().filter(|id| open.contains(id.as_str())).collect();
    let done = task.status == Status::Completed;
    let mut subject_style = if done || !blockers.is_empty() { theme.dim_style() } else { Style::default() };
    if task.status == Status::InProgress {
        subject_style = subject_style.add_modifier(Modifier::BOLD);
    }
    if done {
        subject_style = subject_style.add_modifier(Modifier::CROSSED_OUT);
    }
    let glyph_style = color.map_or_else(Style::default, |color| Style::default().fg(color));
    let mut spans = vec![
        Span::styled(format!("{glyph} "), glyph_style),
        Span::styled(truncate_width(&task.subject, 15.max(columns.saturating_sub(15))), subject_style),
    ];
    if !blockers.is_empty() {
        blockers.sort_by_key(|id| leading_int(id).unwrap_or(0));
        let ids: Vec<String> = blockers.iter().map(|id| format!("#{id}")).collect();
        spans.push(Span::styled(format!(" \u{203a} blocked by {}", ids.join(", ")), theme.dim_style()));
    }
    Line::from(spans)
}
