use std::time::{Duration, Instant};

use ratatui::style::Style;
use ratatui::text::Span;

use super::markdown::Theme;
use crate::tools::{Runtime, TaskInfo};
use crate::workflow::limit_wait;
use crate::workflow::progress;

const EVICT_AFTER: Duration = Duration::from_millis(30_000);
const STATUS_GAP: usize = 2;
const NAME_FLOOR: usize = 8;
const BARS: [usize; 3] = [20, 12, 8];
const BAR_GAP: &str = "  ";
const SEPARATOR: &str = " \u{b7} ";
const WARN_AGENTS: u64 = 25;
const WARN_TOKENS: u64 = 1_500_000;
const TOKENS_PER_AGENT: f64 = 70_000.0;
const WARNING_GLYPH: &str = "\u{26a0}";
const WARN_LONG: &str = "\u{26a0} Large workflow \u{b7} /workflows to stop";
const WARN_SHORT: &str = "\u{26a0} Large workflow";
const CIRCLE: &str = "\u{25ef}";
const PAUSE: &str = "\u{23f8}";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ended {
    Completed,
    Failed,
    Killed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Counts {
    pub done: usize,
    pub failed: usize,
    pub started: usize,
    pub total: usize,
}

impl Counts {
    fn of(rows: &progress::Rows) -> Self {
        let mut counts = Self { total: rows.agents.len(), ..Self::default() };
        for agent in rows.agents.values() {
            match agent.state {
                progress::State::Done => {
                    counts.done += 1;
                    counts.started += 1;
                }
                progress::State::Error | progress::State::Stopped => {
                    counts.failed += 1;
                    counts.started += 1;
                }
                progress::State::Queued | progress::State::Running => {
                    if agent.started_at.is_some() || agent.tokens > 0 {
                        counts.started += 1;
                    }
                }
            }
        }
        counts
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Caps {
    pub agents: u64,
    pub tokens: u64,
}

pub(super) fn caps(guideline: Option<&str>) -> Option<Caps> {
    let gate = crate::config::growthbook_feature("tengu_ochre_gantry");
    if gate.as_ref().and_then(|gate| gate.get("enabled")) == Some(&serde_json::Value::Bool(false)) {
        return None;
    }
    let positive = |value: Option<&serde_json::Value>| value.and_then(serde_json::Value::as_f64).filter(|n| n.is_finite() && *n > 0.0).map(|n| n as u64);
    let env = |name: &str| crate::env_registry::env_int(name).filter(|n| *n > 0).map(|n| n as u64);
    let guideline = match guideline {
        Some("small") => Some(5),
        Some("medium") => Some(10),
        Some("large") => Some(50),
        _ => None,
    };
    let gate = gate.as_ref();
    Some(Caps {
        agents: env("CLAUDE_CODE_WORKFLOW_SIZE_WARNING_AGENTS")
            .or(guideline)
            .or_else(|| positive(gate.and_then(|gate| gate.get("agents"))))
            .unwrap_or(WARN_AGENTS),
        tokens: env("CLAUDE_CODE_WORKFLOW_SIZE_WARNING_TOKENS")
            .or_else(|| positive(gate.and_then(|gate| gate.get("tokens"))))
            .unwrap_or(WARN_TOKENS),
    })
}

pub(super) fn oversized(scheduled: usize, started: usize, tokens: u64, caps: Caps) -> bool {
    let per_agent = if started > 0 { tokens as f64 / started as f64 } else { TOKENS_PER_AGENT };
    let projected = tokens.max((per_agent * scheduled as f64).round() as u64);
    scheduled as u64 > caps.agents || tokens > caps.tokens || projected > caps.tokens
}

#[derive(Debug)]
pub(super) struct Run {
    pub id: String,
    description: String,
    name: Option<String>,
    started: Instant,
    ended: Option<(Instant, Ended)>,
    counts: Counts,
    tokens: u64,
    pause: Option<limit_wait::Status>,
    warned: bool,
}

impl Run {
    pub fn name(&self) -> &str {
        match self.name.as_deref().filter(|name| !name.is_empty()) {
            Some(name) => name,
            None if !self.description.is_empty() => &self.description,
            None => "Dynamic workflow",
        }
    }

    pub fn running(&self) -> bool {
        self.ended.is_none()
    }

    fn warned(&self) -> bool {
        self.running() && self.warned
    }

    fn paused_statuses(&self) -> Option<[Vec<String>; 3]> {
        let wait = self.pause.filter(|_| self.running())?;
        let reset = crate::usage_limits::when(wait.resets_at, false, true, false);
        Some(super::agents_panel::paused_statuses(reset.as_deref(), wait.held_for_login))
    }

    fn bullet(&self, theme: &Theme) -> Option<ratatui::style::Color> {
        match self.ended {
            Some((_, Ended::Completed)) => Some(theme.success),
            Some((_, Ended::Failed | Ended::Killed)) => Some(theme.error),
            None if self.pause.is_some() => Some(theme.warning),
            None if self.counts.failed > 0 => Some(theme.error),
            None => None,
        }
    }

    fn elapsed(&self, now: Instant) -> Duration {
        self.ended.map_or(now, |(at, _)| at).saturating_duration_since(self.started)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Fit {
    bar: usize,
    parts: Vec<(String, bool)>,
}

impl Fit {
    fn new(bar: usize, parts: &[Option<&str>], warning: Option<&str>) -> Self {
        let mut words: Vec<(String, bool)> = parts.iter().flatten().map(|text| (text.to_string(), false)).collect();
        if let Some(warning) = warning {
            words.push((warning.to_string(), true));
        }
        Self { bar, parts: words }
    }

    fn width(&self) -> usize {
        let words = self.parts.iter().map(|(text, _)| text.as_str()).collect::<Vec<_>>().join(SEPARATOR);
        let gap = if self.bar > 0 && !words.is_empty() { bun_width::width(BAR_GAP) } else { 0 };
        self.bar + gap + bun_width::width(&words)
    }
}

fn fits(counts: Counts, elapsed: &str, tokens: u64, warned: bool, bars: &[usize]) -> Vec<Fit> {
    let agents = (counts.total > 0).then(|| format!("{}/{}", counts.done, counts.total));
    let arrow = (tokens > 0).then(|| format!("\u{2193} {}", super::agent_rows::token_count(tokens)));
    let with_word = arrow.as_ref().map(|arrow| format!("{arrow} tokens"));
    let (long, short, glyph) = if warned { (Some(WARN_LONG), Some(WARN_SHORT), Some(WARNING_GLYPH)) } else { (None, None, None) };
    let first = bars[0];
    let last = *bars.last().unwrap_or(&first);
    let elapsed = Some(elapsed);
    let mut out = vec![
        Fit::new(first, &[agents.as_deref(), elapsed, with_word.as_deref()], long),
        Fit::new(first, &[agents.as_deref(), elapsed, with_word.as_deref()], short),
        Fit::new(first, &[elapsed, with_word.as_deref()], short),
        Fit::new(first, &[elapsed, with_word.as_deref()], glyph),
        Fit::new(first, &[elapsed, arrow.as_deref()], glyph),
    ];
    out.extend(bars.iter().map(|bar| Fit::new(*bar, &[arrow.as_deref()], glyph)));
    out.push(Fit::new(last, &[], glyph));
    out.push(Fit::new(last, &[], None));
    out
}

fn filled(counts: Counts, width: usize) -> usize {
    if counts.total == 0 { 0 } else { counts.done * width / counts.total }
}

#[derive(Default)]
pub(super) struct WorkflowRows {
    runs: Vec<Run>,
    reported: Vec<(String, String)>,
}

impl WorkflowRows {
    pub fn refresh(
        &mut self,
        running: &[TaskInfo],
        progress: impl Fn(&str) -> Option<Tracked>,
        caps: impl FnOnce() -> Option<Caps>,
        now: Instant,
    ) {
        for task in running {
            if !self.runs.iter().any(|run| run.id == task.task_id && run.running()) {
                self.runs.retain(|run| run.id != task.task_id);
                self.runs.push(Run {
                    id: task.task_id.clone(),
                    description: super::workflows::display_text(&task.description),
                    name: None,
                    started: now,
                    ended: None,
                    counts: Counts::default(),
                    tokens: 0,
                    pause: None,
                    warned: false,
                });
            }
        }
        let reported = std::mem::take(&mut self.reported);
        self.runs.retain_mut(|run| {
            let mut closing = false;
            let mut closed = None;
            if let Some((name, tracker, ended)) = progress(&run.id) {
                run.name = Some(super::workflows::display_text(&name));
                let (counts, tokens) = tracker.read(|rows| (Counts::of(rows), rows.usage().0));
                run.counts = counts;
                run.tokens = tokens;
                run.pause = tracker.limit_wait();
                closing = ended.is_none();
                closed = ended;
            }
            if run.running() && !running.iter().any(|task| task.task_id == run.id) {
                let status = reported.iter().rev().find(|(id, _)| *id == run.id).map(|(_, status)| status.as_str()).or(closed);
                run.ended = match status {
                    Some("completed") => Some((now, Ended::Completed)),
                    Some("failed") => Some((now, Ended::Failed)),
                    Some("killed" | "stopped") => Some((now, Ended::Killed)),
                    // Its closing events are still going out: the row waits for them.
                    None if closing => return true,
                    _ => return false,
                };
                run.pause = None;
            }
            run.ended.is_none_or(|(at, _)| now.saturating_duration_since(at) < EVICT_AFTER)
        });
        if self.runs.iter().any(Run::running) {
            if let Some(caps) = caps() {
                for run in self.runs.iter_mut().filter(|run| run.running()) {
                    run.warned |= oversized(run.counts.total, run.counts.started, run.tokens, caps);
                }
            }
        }
        // An end reported before its run left the running list waits.
        self.reported = reported.into_iter().filter(|(id, _)| self.runs.iter().any(|run| &run.id == id && run.running())).collect();
    }

    pub fn note_end(&mut self, task_id: &str, status: &str) {
        self.reported.push((task_id.to_string(), status.to_string()));
    }

    pub fn clear(&mut self, task_id: &str) {
        self.runs.retain(|run| run.id != task_id || run.running());
    }

    pub fn listed(&self) -> &[Run] {
        &self.runs
    }
}

pub(super) struct Layout {
    pub prefix: usize,
    pub label: usize,
    pub row: usize,
}

pub(super) fn spans(run: &Run, layout: &Layout, selected: bool, now: Instant, theme: &Theme) -> Vec<Span<'static>> {
    spans_for(run, layout, selected, now, theme, crate::terminal_setup::screen_reader())
}

fn spans_for(run: &Run, layout: &Layout, selected: bool, now: Instant, theme: &Theme, screen_reader: bool) -> Vec<Span<'static>> {
    let counts = run.counts;
    let percent = format!("{}%", filled(counts, 100));
    let paused = run.paused_statuses();
    let options = match &paused {
        Some(statuses) => statuses
            .iter()
            .map(|words| Fit { bar: 0, parts: words.iter().map(|word| (word.clone(), false)).collect() })
            .chain(std::iter::once(Fit { bar: 0, parts: Vec::new() }))
            .collect(),
        None => {
            let bars: Vec<usize> = if screen_reader { vec![bun_width::width(&percent)] } else { BARS.to_vec() };
            fits(counts, &super::workflows::age(run.elapsed(now).as_millis() as u64), run.tokens, run.warned(), &bars)
        }
    };
    let room = layout.row.saturating_sub(layout.prefix + layout.label + STATUS_GAP);
    let fit = options.iter().find(|fit| fit.width() <= room).or(options.last()).cloned().unwrap_or(Fit { bar: 0, parts: Vec::new() });
    let name_width = (layout.label + room).saturating_sub(fit.width()).clamp(NAME_FLOOR.min(layout.label), layout.label);
    let dim = theme.dim_style();
    let text = if selected { Style::default().fg(theme.suggestion) } else { dim };
    let bullet = match run.bullet(theme) {
        Some(color) => Style::default().fg(color),
        None => text,
    };
    let name = crate::scheduled_firing::truncate_width(run.name(), name_width);
    let pad = name_width.saturating_sub(bun_width::width(&name));
    let mut out = vec![
        Span::styled(format!("{} ", if paused.is_some() { PAUSE } else { CIRCLE }), bullet),
        Span::styled(name, text),
        Span::raw(" ".repeat(pad + STATUS_GAP)),
    ];
    let mut status: Vec<Span<'static>> = Vec::new();
    if fit.bar > 0 {
        if screen_reader {
            status.push(Span::styled(percent, text));
        } else {
            let ghostty = crate::runtime_env::var("TERM").as_deref() == Ok("xterm-ghostty") || crate::runtime_env::var("TERM_PROGRAM").as_deref() == Ok("ghostty");
            let (fill, empty) = if ghostty { ("\u{2588}", "\u{2591}") } else { ("\u{25b0}", "\u{25b1}") };
            let done = filled(counts, fit.bar);
            status.push(Span::raw(fill.repeat(done)));
            status.push(Span::styled(empty.repeat(fit.bar - done), dim));
        }
        if !fit.parts.is_empty() {
            status.push(Span::raw(BAR_GAP));
        }
    }
    for (index, (word, warning)) in fit.parts.iter().enumerate() {
        if index > 0 {
            status.push(Span::styled(SEPARATOR, text));
        }
        status.push(Span::styled(word.clone(), if *warning { Style::default().fg(theme.warning) } else { text }));
    }
    let width = layout.row.saturating_sub(layout.prefix + name_width + STATUS_GAP);
    out.extend(super::option_list::truncate_spans(&status, width));
    out
}

pub(super) type Tracked = (String, std::sync::Arc<progress::Tracker>, Option<&'static str>);

pub(super) fn tracked(rt: &Runtime, task_id: &str) -> Option<Tracked> {
    crate::workflow::panel_run(rt, task_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(id: &str, description: &str) -> TaskInfo {
        TaskInfo {
            task_id: id.into(),
            run_id: format!("r-{id}"),
            description: description.into(),
            task_type: "local_workflow".into(),
            subagent_type: None,
        }
    }

    fn text(spans: &[Span<'_>]) -> String {
        spans.iter().map(|span| span.content.as_ref()).collect()
    }

    fn layout(row: usize) -> Layout {
        Layout { prefix: 4, label: 12, row }
    }

    #[test]
    fn a_completed_run_stays_thirty_seconds_and_a_paused_one_leaves() {
        let start = Instant::now();
        let mut rows = WorkflowRows::default();
        rows.refresh(&[task("w1", "Audit"), task("w2", "Sweep")], |_| None, || None, start);
        assert_eq!(rows.listed().len(), 2);
        rows.note_end("w1", "completed");
        rows.note_end("w2", "paused");
        rows.refresh(&[], |_| None, || None, start + Duration::from_secs(1));
        assert_eq!(rows.listed().iter().map(|run| run.id.as_str()).collect::<Vec<_>>(), ["w1"]);
        assert_eq!(rows.listed()[0].ended.map(|(_, how)| how), Some(Ended::Completed));
        rows.refresh(&[], |_| None, || None, start + Duration::from_secs(31));
        assert!(rows.listed().is_empty());
    }

    #[test]
    fn the_status_drops_parts_as_the_row_narrows() {
        let theme = Theme::default();
        let start = Instant::now();
        let mut rows = WorkflowRows::default();
        rows.refresh(&[task("w1", "Audit")], |_| None, || None, start);
        let run = &mut rows.runs[0];
        run.counts = Counts { done: 1, failed: 0, started: 2, total: 4 };
        run.tokens = 12_300;
        let now = start + Duration::from_secs(65);
        let wide = text(&spans_for(run, &layout(80), false, now, &theme, false));
        assert_eq!(wide, format!("{CIRCLE} Audit         \u{25b0}\u{25b0}\u{25b0}\u{25b0}\u{25b0}{}  1/4 \u{b7} 1m05s \u{b7} \u{2193} 12.3k tokens", "\u{25b1}".repeat(15)));
        let narrow = text(&spans_for(run, &layout(36), false, now, &theme, false));
        assert_eq!(narrow, format!("{CIRCLE} Audit         \u{25b0}\u{25b0}{}  \u{2193} 12.3k", "\u{25b1}".repeat(6)));
        let spoken = text(&spans_for(run, &layout(80), false, now, &theme, true));
        assert_eq!(spoken, format!("{CIRCLE} Audit         25%  1/4 \u{b7} 1m05s \u{b7} \u{2193} 12.3k tokens"));
    }

    #[test]
    fn a_run_waiting_out_a_usage_limit_shows_the_pause() {
        let theme = Theme::default();
        let start = Instant::now();
        let mut rows = WorkflowRows::default();
        rows.refresh(&[task("w1", "Audit")], |_| None, || None, start);
        let run = &mut rows.runs[0];
        run.pause = Some(limit_wait::Status { resets_at: 0.0, resume_at_ms: 0.0, waiting_agents: 2, held_for_login: true });
        let line = spans(run, &layout(80), false, start, &theme);
        assert_eq!(text(&line), format!("{PAUSE} Audit         paused \u{b7} login changed \u{b7} send a prompt to continue"));
        assert_eq!(line[0].style.fg, Some(theme.warning));
        let narrow = text(&spans(run, &layout(40), false, start, &theme));
        assert_eq!(narrow, format!("{PAUSE} Audit         paused \u{b7} login changed"));
        let narrowest = text(&spans(run, &layout(36), false, start, &theme));
        assert_eq!(narrowest, format!("{PAUSE} Audit         paused"));
    }

    #[test]
    fn a_large_run_is_warned_until_it_ends() {
        let caps = Caps { agents: 10, tokens: 1_500_000 };
        assert!(!oversized(10, 0, 0, caps));
        assert!(oversized(11, 0, 0, caps));
        assert!(oversized(8, 2, 400_000, Caps { agents: 25, tokens: 1_500_000 }));
        assert!(!oversized(8, 2, 300_000, Caps { agents: 25, tokens: 1_500_000 }));
        assert!(oversized(22, 0, 0, Caps { agents: 25, tokens: 1_500_000 }));
        let theme = Theme::default();
        let start = Instant::now();
        let mut rows = WorkflowRows::default();
        let big = || Some(Caps { agents: 1, tokens: 1_500_000 });
        rows.refresh(&[task("w1", "Audit")], |_| None, big, start);
        rows.runs[0].counts = Counts { done: 0, failed: 0, started: 0, total: 2 };
        rows.refresh(&[task("w1", "Audit")], |_| None, big, start);
        let line = spans(&rows.runs[0], &layout(100), false, start, &theme);
        assert!(text(&line).ends_with("0/2 \u{b7} 0s \u{b7} \u{26a0} Large workflow \u{b7} /workflows to stop"), "{}", text(&line));
        assert_eq!(line.last().map(|span| span.style.fg), Some(Some(theme.warning)));
        rows.note_end("w1", "failed");
        rows.refresh(&[], |_| None, big, start);
        assert!(!text(&spans(&rows.runs[0], &layout(100), false, start, &theme)).contains("Large workflow"));
    }
}
