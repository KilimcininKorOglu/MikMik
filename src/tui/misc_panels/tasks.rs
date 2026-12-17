use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use bun_width::StringWidth;

use super::{head, wrap, wrapped};
use crate::mcp::background::TaskRow;
use crate::tui::hints::{self, Declaration, Hint};
use crate::tui::markdown::Theme;
use crate::tui::option_list::{self, truncate, Item, Row};
use crate::tools::TaskInfo;

pub(in crate::tui) struct Shell {
    pub id: String,
    pub command: String,
    pub description: Option<String>,
    pub started: Instant,
    pub output: PathBuf,
}

pub(in crate::tui) struct Subtask {
    pub id: String,
    pub label: String,
    pub prompt: String,
    pub started: Instant,
    pub model: String,
    pub effort: Option<String>,
    pub agent_type: String,
    pub tokens: u64,
    pub tool_uses: u64,
}

pub(in crate::tui) struct Review {
    pub id: String,
    pub progress: crate::ultrareview::ProgressCell,
}

pub(in crate::tui) struct Scheduled {
    pub id: String,
    pub label: String,
    pub when: String,
}

impl Scheduled {
    pub fn from_job(job: &crate::tools::cron::Job, now_ms: i64) -> Scheduled {
        Scheduled {
            id: job.id.clone(),
            label: crate::scheduled_firing::display_label(&crate::scheduled_firing::loop_prompt_label(&job.prompt)).unwrap_or_default(),
            when: crate::scheduled_firing::session_cron_when(
                &crate::tools::cron::describe(&job.cron),
                (!job.recurring).then_some(job.next_fire_at),
                now_ms,
                false,
            ),
        }
    }

    pub fn from_wakeup(id: String, prompt: &str, scheduled_for: i64, now_ms: i64) -> Scheduled {
        Scheduled {
            id,
            label: crate::scheduled_firing::display_label(&crate::scheduled_firing::loop_prompt_label(prompt)).unwrap_or_default(),
            when: crate::scheduled_firing::session_cron_when("", Some(scheduled_for), now_ms, true),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) enum GoalState {
    Active,
    Paused,
    Waiting,
}

pub(in crate::tui) struct Goal {
    pub condition: String,
    pub state: GoalState,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::tui) enum ForkState {
    Working,
    NeedsInput,
    Settled { state: String, ending: Ending },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) enum Ending {
    Success,
    Failure,
    Stopped,
}

pub(in crate::tui) struct Fork {
    pub id: String,
    pub label: String,
    pub state: ForkState,
}

fn fork_state(record: &serde_json::Map<String, serde_json::Value>) -> ForkState {
    use serde_json::Value;
    let text = |key: &str| record.get(key).and_then(Value::as_str).unwrap_or("");
    let word = text("state");
    let ending = match word {
        "done" => Some(Ending::Success),
        "failed" => Some(Ending::Failure),
        "stopped" => Some(Ending::Stopped),
        _ => None,
    };
    let looping = |key: &str| text(key).trim_start().get(..5).is_some_and(|head| head.eq_ignore_ascii_case("/loop"));
    let wakes = record.get("routine").is_some_and(|routine| !routine.is_null())
        || record.get("selfWake") == Some(&Value::Bool(true))
        || record
            .get("inFlight")
            .and_then(|flight| flight.get("kinds"))
            .and_then(Value::as_array)
            .is_some_and(|kinds| kinds.iter().any(|kind| kind.as_str() == Some("session_cron")))
        || looping("intent")
        || looping("initialPrompt");
    match ending {
        Some(ending) if text("tempo") != "active" && !(ending == Ending::Success && wakes) => {
            ForkState::Settled { state: word.to_string(), ending }
        }
        _ if text("tempo") == "blocked" => ForkState::NeedsInput,
        _ => ForkState::Working,
    }
}

fn fork_rank(state: &ForkState) -> usize {
    match state {
        ForkState::NeedsInput => 0,
        ForkState::Working => 1,
        ForkState::Settled { ending: Ending::Failure, .. } => 2,
        ForkState::Settled { ending: Ending::Success, .. } => 3,
        ForkState::Settled { ending: Ending::Stopped, .. } => 4,
    }
}

pub(in crate::tui) fn session_forks(jobs: &Path, session_id: &str, earlier: &[String]) -> Vec<Fork> {
    let own_job = crate::bg_rv::job_id().map_or_else(|| session_id.chars().take(8).collect(), str::to_string);
    forks_in(jobs, session_id, earlier, &own_job)
}

fn forks_in(jobs: &Path, session_id: &str, earlier: &[String], own_job: &str) -> Vec<Fork> {
    use serde_json::Value;
    let Ok(entries) = std::fs::read_dir(jobs) else { return Vec::new() };
    let records: Vec<(String, serde_json::Map<String, Value>)> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| {
            let id = entry.file_name().to_str()?.to_string();
            let text = std::fs::read_to_string(entry.path().join("state.json")).ok()?;
            let Value::Object(record) = serde_json::from_str(&text).ok()? else { return None };
            Some((id, record))
        })
        .collect();
    let parent_of = |record: &serde_json::Map<String, Value>| record.get("forkParentSessionId").and_then(Value::as_str).map(str::to_string);
    let own_parent = records.iter().find(|(id, _)| id == own_job).and_then(|(_, record)| parent_of(record));
    let after = own_parent
        .and_then(|parent| earlier.iter().position(|id| *id == parent))
        .map_or(0, |index| index + 1);
    let lineage: Vec<&str> = std::iter::once(session_id).chain(earlier[after..].iter().map(String::as_str)).collect();
    let mut forks: Vec<Fork> = records
        .into_iter()
        .filter_map(|(id, record)| {
            let parent = parent_of(&record)?;
            if !lineage.contains(&parent.as_str()) {
                return None;
            }
            let name = record.get("name").and_then(Value::as_str).unwrap_or("");
            let name = crate::agentview::redact(&name.split_whitespace().collect::<Vec<_>>().join(" "));
            let last = name.split('\u{2442}').next_back().map(str::trim).filter(|part| !part.is_empty()).unwrap_or(id.as_str());
            let label = crate::scheduled_firing::display_label(last).unwrap_or_default();
            Some(Fork { state: fork_state(&record), id, label })
        })
        .collect();
    forks.sort_by_key(|fork| fork_rank(&fork.state));
    forks
}

pub(in crate::tui) const FORK_POLL: std::time::Duration = std::time::Duration::from_secs(2);

pub(in crate::tui) enum Outcome {
    Stay,
    Closed,
    Dismissed,
    Stop(String),
    StopSubtask(String),
    OpenWorkflow(String),
    StopWorkflow(String),
    StopMcp(String),
    AnswerMcp,
    StopScheduled(String),
    StopGoal,
    StopFork(String),
    StopReview(String),
    ViewAgent { id: String, name: String },
}

const OUTPUT_TAIL_BYTES: u64 = 8192;
const OUTPUT_SLOTS: usize = 10;

const TITLE_CAP: usize = 200;

const TREE_DEPTH_CAP: usize = 6;

struct Recorded {
    id: String,
    label: String,
    typed: bool,
    stopped: bool,
    kind: String,
    name: String,
    started: Option<SystemTime>,
    last_active: Option<SystemTime>,
    refused: bool,
}

enum History {
    Off,
    Loaded(Vec<Recorded>),
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pick {
    Shell(usize),
    Mcp(usize),
    Subtask,
    Workflow(usize),
    Scheduled(usize),
    Goal,
    History,
    Recorded(usize),
    Fork(usize),
    Review(usize),
}

pub(in crate::tui) struct Tasks {
    shells: Vec<Shell>,
    subtask: Option<Subtask>,
    mcp: Vec<TaskRow>,
    workflows: Vec<TaskInfo>,
    reviews: Vec<Review>,
    scheduled: Vec<Scheduled>,
    goal: Option<Goal>,
    forks: Vec<Fork>,
    history: History,
    history_open: bool,
    subtask_status: &'static str,
    focus: usize,
    scroll: option_list::Scroll,
    detail: bool,
    confirm: Option<Pick>,
    confirm_yes: bool,
    direct: bool,
    hold_stop: bool,
    viewport: Option<(usize, bool)>,
    forks_read: Instant,
}

impl Tasks {
    pub fn new(shells: Vec<Shell>, subtask: Option<Subtask>, mcp: Vec<TaskRow>, workflows: Vec<TaskInfo>) -> Tasks {
        let direct = shells.len() + usize::from(subtask.is_some()) + mcp.len() + workflows.len() == 1;
        let detail = direct && workflows.is_empty();
        Tasks {
            shells,
            subtask,
            mcp,
            workflows,
            reviews: Vec::new(),
            scheduled: Vec::new(),
            goal: None,
            forks: Vec::new(),
            history: History::Off,
            history_open: false,
            subtask_status: "running",
            focus: 0,
            scroll: option_list::Scroll::default(),
            detail,
            confirm: None,
            confirm_yes: false,
            direct,
            hold_stop: false,
            viewport: None,
            forks_read: Instant::now(),
        }
    }

    pub fn with_session_rows(mut self, scheduled: Vec<Scheduled>, goal: Option<Goal>, forks: Vec<Fork>) -> Tasks {
        self.scheduled = scheduled;
        self.goal = goal;
        self.forks = forks;
        self
    }

    pub fn with_reviews(mut self, reviews: Vec<Review>) -> Tasks {
        self.reviews = reviews;
        self
    }

    pub fn with_history(mut self, dir: &Path, running: &[String]) -> Tasks {
        self.history = if !history_enabled() {
            History::Off
        } else {
            match read_recorded(dir, running) {
                Some(rows) => History::Loaded(rows),
                None => History::Failed,
            }
        };
        self
    }

    pub fn set_viewport(&mut self, term_rows: usize, fullscreen: bool) {
        self.viewport = Some((term_rows, fullscreen));
    }

    pub fn set_subtask_status(&mut self, status: &'static str) {
        self.subtask_status = status;
    }

    fn sections(&self) -> Vec<(Option<String>, Vec<Pick>)> {
        let subtask_done = self.subtask.is_some() && self.subtask_status != "running" && self.subtask_status != "stopping";
        let task_rows = self.shells.len() + self.mcp.len() + usize::from(self.subtask.is_some()) + self.workflows.len();
        let session_rows = self.scheduled.len() + usize::from(self.goal.is_some());
        let mut sections: Vec<(Option<String>, Vec<Pick>)> = vec![
            (
                (self.shells.len() < task_rows + session_rows).then(|| "Shells".to_string()),
                (0..self.shells.len()).map(Pick::Shell).collect(),
            ),
            (Some("MCP tasks".into()), (0..self.mcp.len()).map(Pick::Mcp).collect()),
            (Some("Cloud agents".into()), (0..self.reviews.len()).map(Pick::Review).collect()),
            (Some("Background agents".into()), if self.subtask.is_some() && !subtask_done { vec![Pick::Subtask] } else { Vec::new() }),
            (Some("Completed".into()), if subtask_done { vec![Pick::Subtask] } else { Vec::new() }),
            (Some("Dynamic workflows".into()), (0..self.workflows.len()).map(Pick::Workflow).collect()),
            (Some("Scheduled".into()), (0..self.scheduled.len()).map(Pick::Scheduled).collect()),
            (Some("Goal".into()), if self.goal.is_some() { vec![Pick::Goal] } else { Vec::new() }),
        ];
        match &self.history {
            History::Off => {}
            History::Loaded(rows) if self.history_open && !rows.is_empty() => {
                sections.push((Some(format!("Earlier in this session ({})", rows.len())), (0..rows.len()).map(Pick::Recorded).collect()));
            }
            _ => sections.push((None, vec![Pick::History])),
        }
        sections.push((Some("Forks".into()), (0..self.forks.len()).map(Pick::Fork).collect()));
        sections.retain(|(_, items)| !items.is_empty());
        sections
    }

    fn picks(&self) -> Vec<Pick> {
        self.sections().into_iter().flat_map(|(_, items)| items).collect()
    }

    fn focused(&self) -> Option<Pick> {
        self.picks().get(self.focus).copied()
    }

    fn focused_workflow(&self) -> Option<&TaskInfo> {
        match self.focused() {
            Some(Pick::Workflow(index)) => self.workflows.get(index),
            _ => None,
        }
    }

    pub fn initial_workflow(&self) -> Option<&str> {
        self.workflows.first().filter(|_| self.direct).map(|task| task.task_id.as_str())
    }

    fn focused_mcp(&self) -> Option<&TaskRow> {
        match self.focused() {
            Some(Pick::Mcp(index)) => self.mcp.get(index),
            _ => None,
        }
    }

    pub fn mcp_detail(&self) -> bool {
        self.detail && self.focused_mcp().is_some()
    }

    pub fn observe_mcp(&mut self, rows: Vec<TaskRow>) {
        let focused = self.focused().map(|pick| self.pick_id(pick));
        for row in rows {
            if !self.mcp.iter().any(|shown| shown.id == row.id) {
                self.mcp.push(row);
            }
        }
        if let Some(id) = focused {
            if let Some(index) = self.picks().iter().position(|pick| self.pick_id(*pick) == id) {
                self.focus = index;
            }
        }
    }

    pub fn forks_due(&self) -> bool {
        !self.detail && self.confirm.is_none() && self.forks_read.elapsed() >= FORK_POLL
    }

    pub fn refresh_forks(&mut self, forks: Vec<Fork>) {
        self.forks_read = Instant::now();
        let focused = self.focused().map(|pick| self.pick_id(pick));
        self.forks = forks;
        let picks = self.picks();
        match focused.and_then(|id| picks.iter().position(|pick| self.pick_id(*pick) == id)) {
            Some(index) => self.focus = index,
            None => self.focus = self.focus.min(picks.len().saturating_sub(1)),
        }
    }

    pub fn fork_label(&self, id: &str) -> Option<String> {
        self.forks.iter().find(|fork| fork.id == id).map(|fork| fork.label.clone())
    }

    pub fn scheduled_label(&self, id: &str) -> Option<String> {
        self.scheduled.iter().find(|task| task.id == id).map(|task| task.label.clone())
    }

    pub fn subtask_detail(&self) -> bool {
        self.detail && self.focused() == Some(Pick::Subtask)
    }

    fn pick_id(&self, pick: Pick) -> String {
        match pick {
            Pick::Shell(index) => self.shells[index].id.clone(),
            Pick::Mcp(index) => self.mcp[index].id.clone(),
            Pick::Subtask => self.subtask.as_ref().map_or_else(String::new, |task| task.id.clone()),
            Pick::Workflow(index) => self.workflows[index].task_id.clone(),
            Pick::Scheduled(index) => self.scheduled[index].id.clone(),
            Pick::Goal => "__goal__".into(),
            Pick::History => "__subagent_history__".into(),
            Pick::Recorded(index) => match &self.history {
                History::Loaded(rows) => rows[index].id.clone(),
                _ => String::new(),
            },
            Pick::Fork(index) => self.forks[index].id.clone(),
            Pick::Review(index) => self.reviews[index].id.clone(),
        }
    }

    fn stoppable(&self, pick: Pick) -> bool {
        match pick {
            Pick::Shell(_) | Pick::Workflow(_) | Pick::Scheduled(_) | Pick::Goal | Pick::Review(_) => true,
            Pick::Mcp(index) => self.mcp[index].display.lock().ended_ms.is_none(),
            Pick::Subtask => self.subtask_status == "running",
            Pick::Fork(index) => !matches!(self.forks[index].state, ForkState::Settled { .. }),
            Pick::History | Pick::Recorded(_) => false,
        }
    }

    fn stop(&self, pick: Pick) -> Outcome {
        match pick {
            Pick::Shell(index) => Outcome::Stop(self.shells[index].id.clone()),
            Pick::Mcp(index) if self.stoppable(pick) => Outcome::StopMcp(self.mcp[index].id.clone()),
            Pick::Workflow(index) => Outcome::StopWorkflow(self.workflows[index].task_id.clone()),
            Pick::Subtask if self.stoppable(pick) => {
                self.subtask.as_ref().map_or(Outcome::Stay, |task| Outcome::StopSubtask(task.id.clone()))
            }
            _ => Outcome::Stay,
        }
    }

    fn stop_focused(&mut self) -> Outcome {
        let Some(pick) = self.focused() else { return Outcome::Stay };
        if !self.stoppable(pick) {
            return Outcome::Stay;
        }
        if matches!(pick, Pick::Scheduled(_) | Pick::Goal | Pick::Fork(_) | Pick::Review(_)) {
            self.confirm = Some(pick);
            self.confirm_yes = false;
            return Outcome::Stay;
        }
        self.stop(pick)
    }

    pub fn key(&mut self, key: KeyEvent) -> Outcome {
        if let Some(pick) = self.confirm {
            match super::super::risky_confirm::key(&mut self.confirm_yes, &key) {
                super::super::risky_confirm::Answer::Stay => {}
                super::super::risky_confirm::Answer::Yes => return self.confirmed(pick),
                super::super::risky_confirm::Answer::No => self.confirm = None,
            }
            return Outcome::Stay;
        }
        if self.detail {
            match key.code {
                KeyCode::Enter if self.focused_mcp().and_then(|task| task.questions.as_ref()).is_some_and(|questions| questions.open()) => {
                    return Outcome::AnswerMcp;
                }
                KeyCode::Esc if !self.mcp_detail() => return Outcome::Dismissed,
                KeyCode::Enter | KeyCode::Char(' ') => return Outcome::Dismissed,
                KeyCode::Left | KeyCode::Esc if self.direct && self.picks().len() <= 1 => return Outcome::Closed,
                KeyCode::Left | KeyCode::Esc => {
                    self.direct = false;
                    self.detail = false;
                }
                KeyCode::Char('x') if key.modifiers.is_empty() => {
                    let Some(pick) = self.focused() else { return Outcome::Stay };
                    return self.stop(pick);
                }
                _ => {}
            }
            return Outcome::Stay;
        }
        let count = self.picks().len();
        let Some(key) = option_list::read_key(count, &self.scroll, &mut self.focus, key) else { return Outcome::Stay };
        match key.code {
            KeyCode::Esc => return Outcome::Closed,
            KeyCode::Up | KeyCode::Down | KeyCode::Home | KeyCode::End => {
                let focus = match key.code {
                    KeyCode::Up => self.focus.saturating_sub(1),
                    KeyCode::Down => (self.focus + 1).min(count.saturating_sub(1)),
                    KeyCode::Home => 0,
                    _ => count.saturating_sub(1),
                };
                if focus != self.focus {
                    self.focus = focus;
                    self.hold_stop = false;
                }
            }
            KeyCode::Enter if count > 0 => return self.open_focused(),
            KeyCode::Char('x') if key.modifiers.is_empty() => {
                if std::mem::take(&mut self.hold_stop) {
                    return Outcome::Stay;
                }
                return self.stop_focused();
            }
            _ => {}
        }
        Outcome::Stay
    }

    fn open_focused(&mut self) -> Outcome {
        match self.focused() {
            Some(Pick::Workflow(index)) => Outcome::OpenWorkflow(self.workflows[index].task_id.clone()),
            Some(Pick::Shell(_) | Pick::Mcp(_) | Pick::Subtask) => {
                self.detail = true;
                Outcome::Stay
            }
            Some(Pick::History) => {
                if matches!(&self.history, History::Loaded(rows) if !rows.is_empty()) {
                    self.history_open = true;
                    if let Some(first) = self.picks().iter().position(|pick| matches!(pick, Pick::Recorded(_))) {
                        self.focus = first;
                    }
                }
                Outcome::Stay
            }
            Some(Pick::Recorded(index)) => match &mut self.history {
                History::Loaded(rows) if !rows[index].typed => {
                    rows[index].refused = true;
                    Outcome::Stay
                }
                History::Loaded(rows) => Outcome::ViewAgent { id: rows[index].id.clone(), name: rows[index].name.clone() },
                _ => Outcome::Stay,
            },
            _ => Outcome::Stay,
        }
    }

    pub fn refuse(&mut self, id: &str) {
        if let History::Loaded(rows) = &mut self.history {
            if let Some(row) = rows.iter_mut().find(|row| row.id == id) {
                row.refused = true;
            }
        }
    }

    fn confirmed(&mut self, pick: Pick) -> Outcome {
        self.confirm = None;
        match pick {
            Pick::Scheduled(index) => Outcome::StopScheduled(self.scheduled[index].id.clone()),
            Pick::Goal => Outcome::StopGoal,
            Pick::Fork(index) => Outcome::StopFork(self.forks[index].id.clone()),
            Pick::Review(index) => Outcome::StopReview(self.reviews[index].id.clone()),
            _ => Outcome::Stay,
        }
    }

    pub fn stopped(&mut self, id: &str) -> Outcome {
        let Some(index) = self.picks().iter().position(|pick| self.pick_id(*pick) == id) else { return Outcome::Stay };
        let mut back = false;
        if let Some(at) = self.shells.iter().position(|shell| shell.id == id) {
            self.shells.remove(at);
        } else if let Some(at) = self.mcp.iter().position(|task| task.id == id) {
            self.mcp.remove(at);
            back = true;
        } else if let Some(at) = self.workflows.iter().position(|task| task.task_id == id) {
            self.workflows.remove(at);
        } else if let Some(at) = self.scheduled.iter().position(|task| task.id == id) {
            self.scheduled.remove(at);
        } else if let Some(at) = self.forks.iter().position(|fork| fork.id == id) {
            self.forks.remove(at);
        } else if let Some(at) = self.reviews.iter().position(|review| review.id == id) {
            self.reviews.remove(at);
        } else if id == "__goal__" {
            self.goal = None;
        } else {
            return Outcome::Stay;
        }
        if self.detail && self.direct && !back {
            return Outcome::Closed;
        }
        if back {
            self.direct = false;
        }
        self.detail = false;
        if index == self.focus {
            self.hold_stop = true;
        } else if index < self.focus {
            self.focus -= 1;
        }
        self.focus = self.focus.min(self.picks().len().saturating_sub(1));
        Outcome::Stay
    }

    fn subtitle(&self) -> Option<String> {
        let scheduled = self.scheduled.len();
        let tasks = self.shells.len() + self.mcp.len() + usize::from(self.subtask.is_some()) + self.workflows.len() + self.reviews.len();
        if scheduled > 0 {
            let total = tasks + scheduled;
            return Some(if total == scheduled {
                format!("{total} scheduled {}", if total == 1 { "task" } else { "tasks" })
            } else {
                background_tasks(total)
            });
        }
        let count = |n: usize, one: &str, many: &str| if n == 1 { one.to_string() } else { format!("{n} {many}") };
        Some(match (self.shells.len(), self.mcp.len(), usize::from(self.subtask.is_some()), self.workflows.len(), self.reviews.len()) {
            (0, 0, 0, 0, 0) => return None,
            (n, 0, 0, 0, 0) => count(n, "1 shell", "shells"),
            (0, n, 0, 0, 0) => count(n, "1 MCP task", "MCP tasks"),
            (0, 0, n, 0, 0) => count(n, "1 background agent", "background agents"),
            (0, 0, 0, n, 0) => count(n, "1 background dynamic workflow", "background dynamic workflows"),
            (0, 0, 0, 0, n) => format!("{} {}", crate::tui::agents_panel::CLOUD_GLYPH, count(n, "1 cloud session", "cloud sessions")),
            _ => background_tasks(tasks),
        })
    }

    fn item(&self, pick: Pick, now: SystemTime, fork: Option<&super::super::ForkRun>, theme: &Theme) -> Item {
        let running = Some(running_icon().to_string());
        match pick {
            Pick::Shell(index) => Item { icon: running, icon_style: None, label: self.shells[index].command.clone(), meta: vec!["running".into()], description: None },
            Pick::Mcp(index) => {
                let task = &self.mcp[index];
                let display = task.display.lock();
                let waiting = task.questions.as_ref().is_some_and(|questions| questions.waiting());
                let icon = if display.ended_ms.is_none() { running_icon() } else { status_icon(&display.status) };
                let said = (display.ended_ms.is_some() && display.status == "cancelled").then_some("stopped:");
                Item {
                    icon: Some(icon.to_string()),
                    icon_style: Some(status_style(icon, said, theme)),
                    label: task.title.clone(),
                    meta: vec![
                        if waiting { "needs your input".into() } else { display.status.clone() },
                        task.server_id.clone().unwrap_or_default(),
                        display.message.clone().unwrap_or_default(),
                    ],
                    description: None,
                }
            }
            Pick::Subtask => {
                let task = self.subtask.as_ref().expect("subtask row");
                let reported = fork.is_some_and(|fork| fork.subtask && fork.agent_id == task.id);
                let (icon, meta) = match self.subtask_status {
                    "running" | "stopping" => (running_icon(), "running".to_string()),
                    _ if reported => (TICK, "done, unread".to_string()),
                    _ => (TICK, "done".to_string()),
                };
                Item { icon: Some(icon.into()), icon_style: Some(status_style(icon, None, theme)), label: task.label.clone(), meta: vec![meta], description: None }
            }
            Pick::Workflow(index) => Item {
                icon: running,
                icon_style: None,
                label: super::super::workflows::display_text(&self.workflows[index].description),
                meta: vec!["running".into()],
                description: None,
            },
            Pick::Scheduled(index) => {
                let task = &self.scheduled[index];
                Item { icon: Some(CIRCLE.into()), icon_style: Some(status_style(CIRCLE, Some(HIDDEN), theme)), label: task.label.clone(), meta: vec![task.when.clone()], description: None }
            }
            Pick::Goal => {
                let goal = self.goal.as_ref().expect("goal row");
                let (icon, word) = match goal.state {
                    GoalState::Active => (running_icon(), "active"),
                    GoalState::Paused => (CIRCLE, "paused"),
                    GoalState::Waiting => (CIRCLE, "waiting"),
                };
                Item { icon: Some(icon.into()), icon_style: Some(status_style(icon, Some(HIDDEN), theme)), label: goal.condition.clone(), meta: vec![word.into()], description: None }
            }
            Pick::History => {
                let label = match &self.history {
                    _ if crate::tui::panel::screen_reader_mode() => "Earlier in this session".into(),
                    History::Loaded(rows) => format!("Earlier in this session ({})", rows.len()),
                    History::Failed => "Earlier in this session (could not be read)".into(),
                    History::Off => "Earlier in this session".into(),
                };
                Item { icon: None, icon_style: None, label, meta: Vec::new(), description: None }
            }
            Pick::Recorded(index) => {
                let History::Loaded(rows) = &self.history else { unreachable!("recorded rows come from a loaded history") };
                let row = &rows[index];
                let started = row.started.map(|at| relative(at, now)).unwrap_or_default();
                let last = row.last_active.map(|at| relative(at, now)).unwrap_or_default();
                Item {
                    icon: None,
                    icon_style: None,
                    label: row.label.clone(),
                    meta: vec![
                        if row.refused { "cannot be opened".into() } else { String::new() },
                        if row.stopped { "stopped".into() } else { String::new() },
                        row.kind.clone(),
                        if started.is_empty() { String::new() } else { format!("started {started}") },
                        if !last.is_empty() && last != started { format!("last active {last}") } else { String::new() },
                    ],
                    description: None,
                }
            }
            Pick::Fork(index) => {
                let fork = &self.forks[index];
                let (icon, when) = match &fork.state {
                    ForkState::Working => (running_icon(), "working".to_string()),
                    ForkState::NeedsInput => (WARNING, "needs input".to_string()),
                    ForkState::Settled { state, ending } => (match ending {
                        Ending::Success => TICK,
                        Ending::Failure => CROSS,
                        Ending::Stopped => BULLET,
                    }, state.clone()),
                };
                Item { icon: Some(icon.into()), icon_style: Some(status_style(icon, Some(HIDDEN), theme)), label: fork.label.clone(), meta: vec![when], description: None }
            }
            Pick::Review(index) => {
                let progress = self.reviews[index].progress.lock().unwrap_or_else(|error| error.into_inner()).clone();
                Item {
                    icon: Some(crate::tui::agents_panel::CLOUD_GLYPH.into()),
                    icon_style: None,
                    label: "ultrareview".into(),
                    meta: vec![crate::ultrareview::progress_text(progress.as_ref())],
                    description: None,
                }
            }
        }
    }

    pub fn lines(&self, width: usize, columns: usize, accent: Color, theme: &Theme, fork: Option<&super::super::ForkRun>) -> Vec<Line<'static>> {
        let inner = width.saturating_sub(4).max(1);
        if let Some(pick) = self.confirm {
            return self.confirm_lines(pick, width, inner, theme);
        }
        let dim = theme.dim_style();
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let status = |task: &Subtask| {
            match fork.filter(|fork| fork.subtask && fork.agent_id == task.id) {
                Some(fork) if fork.handle.as_ref().is_none_or(|handle| handle.is_finished()) => "completed",
                Some(_) => "running",
                None => "completed",
            }
        };
        if let Some(task) = self.subtask.as_ref().filter(|_| self.subtask_detail()) {
            let state = status(task);
            let mut subtitle = Vec::new();
            if state != "running" {
                subtitle.push(format!("{TICK} Completed"));
            }
            let agent_type = task.agent_type.chars().filter(|ch| !matches!(*ch as u32, 0x00..=0x08 | 0x0e..=0x1f | 0x7f..=0x9f)).collect::<String>();
            let agent_type = agent_type.split_whitespace().collect::<Vec<_>>().join(" ");
            if !agent_type.is_empty() {
                subtitle.push(agent_type);
            }
            subtitle.push(duration(task.started.elapsed().as_secs()));
            if task.tokens > 0 {
                subtitle.push(format!("{} tokens", crate::model::unknown::window_label(task.tokens)));
            }
            if task.tool_uses > 0 {
                subtitle.push(format!("{} {}", task.tool_uses, if task.tool_uses == 1 { "tool" } else { "tools" }));
            }
            subtitle.extend(model_label(&task.model, task.effort.as_deref()));
            let mut out = titled(width, &task.label, Some(&subtitle.join(" \u{b7} ")), accent, dim);
            out.push(Line::default());
            out.push(Line::from(vec![Span::raw("  "), Span::styled("Prompt", bold)]));
            let prompt = if task.prompt.chars().count() > 300 { format!("{}\u{2026}", task.prompt.chars().take(297).collect::<String>()) } else { task.prompt.clone() };
            wrapped(&mut out, "  ", &prompt, inner, Style::default());
            out.push(Line::default());
            out.extend(hint_line(&detail_hints(!self.direct || self.picks().len() > 1, state == "running", inner), inner, dim));
            return out;
        }
        if let Some(shell) = self.focused().and_then(|pick| match pick {
            Pick::Shell(index) => self.shells.get(index),
            _ => None,
        }).filter(|_| self.detail) {
            let name = shell.description.as_deref().filter(|text| !text.trim().is_empty()).unwrap_or(shell.command.as_str());
            let mut out = titled(width, &truncate(name, TITLE_CAP), Some("shell"), Color::Reset, dim);
            out.push(Line::default());
            const LABEL: usize = 8;
            let inner = columns.saturating_sub(6);
            let values = inner.saturating_sub(LABEL + 2).max(1);
            let mut field = |label: &str, value: &str, style: Style| {
                if crate::tui::panel::grid_value_wraps(LABEL + 2, inner, value) {
                    out.push(Line::from(vec![Span::raw("  "), Span::styled(label.to_string(), bold)]));
                    for row in wrap(value, inner.max(1)) {
                        out.push(Line::from(vec![Span::raw("  "), Span::styled(row, style)]));
                    }
                    return;
                }
                for (index, row) in wrap(value, values).into_iter().enumerate() {
                    let label = if index == 0 { label } else { "" };
                    out.push(Line::from(vec![
                        Span::raw("  "),
                        Span::styled(label.to_string(), bold),
                        Span::raw(" ".repeat(LABEL + 2 - label.chars().count())),
                        Span::styled(row, style),
                    ]));
                }
            };
            field("Status:", "running", Style::default());
            field("Runtime:", &duration(shell.started.elapsed().as_secs()), Style::default());
            field("Command:", &truncate(&shell.command, 280), Style::default());
            out.push(Line::default());
            out.push(Line::from(vec![Span::raw("  "), Span::styled("Output", bold)]));
            output_box(&mut out, &shell.output, columns, dim);
            out.push(Line::default());
            out.extend(hint_line(&detail_hints(!self.direct || self.picks().len() > 1, true, inner), inner, dim));
            return out;
        }
        if let Some(task) = self.focused_mcp().filter(|_| self.detail) {
            let display = task.display.lock();
            let running = display.ended_ms.is_none();
            let mut out = titled(width, &truncate(&task.title, inner), Some("MCP task"), accent, dim);
            out.push(Line::default());
            let elapsed = display.ended_ms.unwrap_or_else(|| crate::transcript::now_millis() as u64)
                .saturating_sub(task.started_ms);
            let runtime = match display.poll_ms.filter(|_| running) {
                Some(ms) => format!("{} · checks every {:?}", duration(elapsed / 1000), std::time::Duration::from_millis(ms)),
                None => duration(elapsed / 1000),
            };
            let mut status = display.status.replace('_', " ");
            if let Some(message) = &display.message {
                status = format!("{status} · {}", truncate(message, 240));
            }
            let mut rows: Vec<(&str, String)> = vec![("Status:", status), ("Runtime:", runtime), ("Task:", task.id.clone())];
            if let Some(id) = &task.server_id {
                rows.push(("Server task:", id.clone()));
            }
            mcp_table(&mut out, &rows, columns.saturating_sub(6), bold);
            let awaiting_answer = running && task.questions.as_ref().is_some_and(|questions| questions.waiting());
            if awaiting_answer {
                out.push(Line::default());
                out.push(Line::from(vec![Span::raw("  "), Span::styled(format!("{WARNING} The server is waiting for your answer"), Style::default().fg(theme.warning))]));
            } else if running && display.status == "input_required" {
                out.push(Line::default());
                wrapped(&mut out, "  ", "Waiting for the server", inner, dim);
            }
            if running && task.server_id.is_some() {
                out.push(Line::default());
                wrapped(&mut out, "  ", "Runs on the server, and keeps running after you exit this session.", inner, dim);
            }
            out.push(Line::default());
            out.extend(hint_line(&mcp_detail_hints(running, awaiting_answer, inner), inner, dim));
            return out;
        }
        self.list_lines(width, inner, theme, fork)
    }

    fn list_lines(&self, width: usize, inner: usize, theme: &Theme, fork: Option<&super::super::ForkRun>) -> Vec<Line<'static>> {
        let dim = theme.dim_style();
        let mut out = titled(width, "Background", self.subtitle().as_deref(), Color::Reset, dim);
        let sections = self.sections();
        let picks: Vec<Pick> = sections.iter().flat_map(|(_, items)| items.iter().copied()).collect();
        let only_history = sections.iter().all(|(_, items)| items.iter().all(|pick| matches!(pick, Pick::History | Pick::Recorded(_))));
        if only_history {
            out.push(Line::default());
            out.push(Line::from(vec![Span::raw("  "), Span::styled("No tasks currently running", dim)]));
        }
        let now = SystemTime::now();
        if !picks.is_empty() {
            out.push(Line::default());
            let any_icon = picks.iter().any(|pick| self.item(*pick, now, fork, theme).icon.is_some());
            let mut rows = Vec::new();
            for (index, (heading, items)) in sections.iter().enumerate() {
                if index > 0 {
                    rows.push(Row::Heading(Vec::new()));
                }
                if let Some(heading) = heading {
                    rows.push(Row::Heading(vec![Span::styled(heading.clone(), Style::default().add_modifier(Modifier::BOLD))]));
                }
                for pick in items {
                    let mut item = self.item(*pick, now, fork, theme);
                    // The icon column stays open on a row without an icon.
                    if any_icon && item.icon.is_none() {
                        item.icon = Some(" ".into());
                    }
                    rows.push(Row::Item(item));
                }
            }
            let visible = match self.viewport {
                Some((term_rows, fullscreen)) => option_list::visible_rows(term_rows, 6, fullscreen),
                None => usize::MAX / 4,
            };
            let cursor = self.focus.min(picks.len() - 1);
            for line in option_list::render(&rows, cursor, false, visible, inner, theme, Style::default().fg(theme.suggestion), &self.scroll) {
                out.push(option_list::indent("  ", line));
            }
        }
        out.push(Line::default());
        out.extend(hint_line(&self.list_hints(&picks, only_history, inner), inner, dim));
        out
    }

    fn list_hints(&self, picks: &[Pick], only_history: bool, inner: usize) -> String {
        let focused = picks.get(self.focus.min(picks.len().saturating_sub(1))).copied();
        let stop = if focused.is_some_and(|pick| self.stoppable(pick)) { "stop" } else { "" };
        let enter = match focused {
            None | Some(Pick::Shell(_) | Pick::Mcp(_) | Pick::Subtask | Pick::Workflow(_)) => "view",
            Some(Pick::Recorded(index)) => match &self.history {
                History::Loaded(rows) if rows[index].typed && !rows[index].refused => "view",
                _ => "",
            },
            Some(Pick::History) => match &self.history {
                History::Loaded(rows) if !rows.is_empty() => "show",
                _ => "",
            },
            _ => "",
        };
        let mut declarations = Vec::new();
        if only_history {
            declarations.push(Declaration::empty_list());
        }
        declarations.push(hints::list_declaration(picks.len(), true, &[("x", stop), ("f", "")]));
        hints::dialog_row(&declarations, Vec::new(), Some(enter), Some("close"), Some(inner))
    }

    fn confirm_lines(&self, pick: Pick, width: usize, inner: usize, theme: &Theme) -> Vec<Line<'static>> {
        let dim = theme.dim_style();
        let (title, detail) = match pick {
            Pick::Scheduled(index) => ("Stop this scheduled task?", self.scheduled[index].label.clone()),
            Pick::Goal => ("Stop the goal?", self.goal.as_ref().map_or_else(String::new, |goal| goal.condition.clone())),
            Pick::Fork(index) => ("Stop this fork?", self.forks[index].label.clone()),
            Pick::Review(_) => (
                "Stop ultrareview?",
                "This tries to stop the review and archive its cloud session. You can't resume it, and you won't get its findings.".to_string(),
            ),
            _ => ("", String::new()),
        };
        let mut out = head(width, title, theme.warning);
        out.push(Line::default());
        wrapped(&mut out, "  ", &detail, inner, dim);
        out.push(Line::default());
        let highlight = Style::default().fg(theme.suggestion);
        for (yes, label) in [(true, "Yes, stop"), (false, "No, keep running")] {
            let focused = yes == self.confirm_yes;
            out.push(Line::from(vec![
                Span::raw("  "),
                if focused { Span::styled("\u{276f} ", highlight) } else { Span::raw("  ") },
                Span::styled(label.to_string(), if focused { highlight } else { Style::default() }),
            ]));
        }
        out.push(Line::default());
        let text = hints::dialog_row(&[hints::list_select(2)], Vec::new(), None, None, Some(inner));
        out.extend(hint_line(&text, inner, dim));
        out
    }
}

fn background_tasks(count: usize) -> String {
    format!("{count} background {}", if count == 1 { "task" } else { "tasks" })
}

fn detail_hints(back: bool, running: bool, inner: usize) -> String {
    let mut keys = vec![Hint::on("left", if back { "go back" } else { "" })];
    if running {
        keys.push(Hint::on("x", "stop"));
    }
    keys.push(Hint::action("confirm:yes", "Confirmation", Some("")));
    keys.push(Hint { on: vec!["enter".into(), " ".into()], hint: Some("close".into()), ..Hint::default() });
    hints::dialog_row(&[], keys, None, Some("close"), Some(inner))
}

fn mcp_detail_hints(running: bool, answer: bool, inner: usize) -> String {
    let mut keys = vec![Hint::on("left", "")];
    if running {
        keys.push(Hint::on("x", "stop"));
    }
    if answer {
        keys.push(Hint::action("confirm:yes", "Confirmation", Some("answer")));
    }
    keys.push(Hint::action("confirm:yes", "Confirmation", Some("")));
    keys.push(Hint { on: vec!["enter".into(), " ".into()], hint: Some("close".into()), ..Hint::default() });
    hints::dialog_row(&[], keys, None, Some("go back"), Some(inner))
}

fn mcp_table(out: &mut Vec<Line<'static>>, rows: &[(&str, String)], inner: usize, bold: Style) {
    let label_width = rows.iter().map(|(label, _)| label.chars().count()).max().unwrap_or(0) + 2;
    let values = inner.saturating_sub(label_width).max(1);
    for (label, value) in rows {
        if crate::tui::panel::grid_value_wraps(label_width, inner, value) {
            out.push(Line::from(vec![Span::raw("  "), Span::styled(label.to_string(), bold)]));
            for row in wrap(value, inner.max(1)) {
                out.push(Line::from(vec![Span::raw("  "), Span::raw(row)]));
            }
            continue;
        }
        for (index, row) in wrap(value, values).into_iter().enumerate() {
            let label = if index == 0 { *label } else { "" };
            out.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(label.to_string(), bold),
                Span::raw(" ".repeat(label_width - label.chars().count())),
                Span::raw(row),
            ]));
        }
    }
}

fn titled(width: usize, title: &str, subtitle: Option<&str>, accent: Color, dim: Style) -> Vec<Line<'static>> {
    let mut out = head(width, title, accent);
    if let Some(subtitle) = subtitle.filter(|text| !text.is_empty()) {
        out.push(Line::from(vec![Span::raw("  "), Span::styled(subtitle.to_string(), dim)]));
    }
    out
}

fn hint_line(text: &str, inner: usize, dim: Style) -> Vec<Line<'static>> {
    wrap(text, inner).into_iter().map(|row| Line::from(vec![Span::raw("  "), Span::styled(row, dim)])).collect()
}

fn running_icon() -> &'static str {
    if cfg!(target_os = "macos") { "\u{23fa}" } else { "\u{25cf}" }
}

const TICK: &str = "\u{2714}";
const CROSS: &str = "\u{2718}";
const WARNING: &str = "\u{26a0}";
const CIRCLE: &str = "\u{25ef}";
const BULLET: &str = "\u{2022}";

fn status_icon(status: &str) -> &'static str {
    match status {
        "completed" => TICK,
        "failed" => CROSS,
        "cancelled" => WARNING,
        _ => CIRCLE,
    }
}

const HIDDEN: &str = crate::terminal_io::screen_reader::HIDDEN;

fn status_style(icon: &str, said: Option<&str>, theme: &Theme) -> Style {
    let style = match icon {
        TICK => Style::default().fg(theme.success),
        CROSS => Style::default().fg(theme.error),
        WARNING => Style::default().fg(theme.warning),
        _ => theme.dim_style(),
    };
    said.map_or(style, |label| style.patch(crate::terminal_io::screen_reader::spoken(label)))
}

fn relative(at: SystemTime, now: SystemTime) -> String {
    let secs = now.duration_since(at).map(|age| age.as_secs()).unwrap_or(0);
    if secs == 0 {
        return "0 seconds ago".into();
    }
    crate::tui::resume_picker::ago(secs)
}

fn history_enabled() -> bool {
    if let Ok(value) = crate::runtime_env::var("CLAUDE_CODE_SUBAGENT_HISTORY") {
        return !value.is_empty();
    }
    !matches!(crate::config::growthbook_feature("tengu_rustling_crescent"), Some(serde_json::Value::Bool(false)))
}

fn read_recorded(dir: &Path, skip: &[String]) -> Option<Vec<Recorded>> {
    struct Node {
        id: String,
        parent: Option<String>,
        description: Option<String>,
        name: Option<String>,
        agent_type: Option<String>,
        stopped: bool,
        started: Option<SystemTime>,
        last_active: Option<SystemTime>,
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(_) => return None,
    };
    let mut nodes = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(id) = name.strip_prefix("agent-").and_then(|rest| rest.strip_suffix(".jsonl")) else { continue };
        if id.is_empty() || !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let meta: serde_json::Value = std::fs::read_to_string(dir.join(format!("agent-{id}.meta.json")))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        let text = |key: &str| meta.get(key).and_then(serde_json::Value::as_str).map(str::to_string).filter(|text| !text.is_empty());
        if meta.get("isObserver").and_then(serde_json::Value::as_bool) == Some(true) || meta.get("taskKind").is_some() {
            continue;
        }
        let body = std::fs::read_to_string(entry.path()).unwrap_or_default();
        let stamp = |line: &str| {
            serde_json::from_str::<serde_json::Value>(line).ok()
                .and_then(|row| row.get("timestamp").and_then(serde_json::Value::as_str).map(str::to_string))
                .and_then(|stamp| chrono::DateTime::parse_from_rfc3339(&stamp).ok())
                .map(|stamp| SystemTime::UNIX_EPOCH + std::time::Duration::from_millis(stamp.timestamp_millis().max(0) as u64))
        };
        nodes.push(Node {
            id: id.to_string(),
            parent: text("parentAgentId"),
            description: text("description"),
            name: text("name"),
            agent_type: text("agentType"),
            stopped: meta.get("stoppedByUser").and_then(serde_json::Value::as_bool) == Some(true),
            started: body.lines().find_map(stamp),
            last_active: body.lines().rev().find_map(stamp),
        });
    }
    nodes.sort_by(|a, b| match (a.started, b.started) {
        (Some(x), Some(y)) => x.cmp(&y).then_with(|| a.id.cmp(&b.id)),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.id.cmp(&b.id),
    });
    let index_of = |id: &str| nodes.iter().position(|node| node.id == id);
    let parent_of = |at: usize| -> Option<usize> {
        let parent = index_of(nodes[at].parent.as_deref()?)?;
        let mut seen = vec![at];
        let mut walk = Some(parent);
        while let Some(step) = walk {
            if seen.contains(&step) {
                return None;
            }
            seen.push(step);
            walk = nodes[step].parent.as_deref().and_then(index_of);
        }
        Some(parent)
    };
    let parents: Vec<Option<usize>> = (0..nodes.len()).map(parent_of).collect();
    let children = |of: Option<usize>| -> Vec<usize> { (0..nodes.len()).filter(|at| parents[*at] == of).collect() };
    fn visible(level: Vec<usize>, skip: &dyn Fn(usize) -> bool, children: &dyn Fn(Option<usize>) -> Vec<usize>) -> Vec<usize> {
        let mut out = Vec::new();
        let mut stack: Vec<usize> = level.into_iter().rev().collect();
        while let Some(at) = stack.pop() {
            if skip(at) {
                stack.extend(children(Some(at)).into_iter().rev());
            } else {
                out.push(at);
            }
        }
        out
    }
    let skipped = |at: usize| skip.contains(&nodes[at].id);
    let mut rows = Vec::new();
    let mut stack: Vec<(usize, usize, bool)> = {
        let level = visible(children(None), &skipped, &children);
        let last = level.len().saturating_sub(1);
        level.into_iter().enumerate().map(|(position, at)| (at, 0, position == last)).rev().collect()
    };
    while let Some((at, depth, last_sibling)) = stack.pop() {
        let node = &nodes[at];
        let prefix = if depth == 0 {
            String::new()
        } else {
            format!("{}{} ", "\u{2502} ".repeat(depth.min(TREE_DEPTH_CAP) - 1), if last_sibling { "\u{2514}" } else { "\u{251c}" })
        };
        rows.push(Recorded {
            id: node.id.clone(),
            label: format!("{prefix}{}", node.description.clone().unwrap_or_else(|| node.id.clone())),
            typed: node.agent_type.is_some(),
            stopped: node.stopped,
            kind: node.name.as_ref().map(|name| format!("@{name}")).or_else(|| node.agent_type.clone()).unwrap_or_default(),
            name: node.name.clone().or_else(|| node.agent_type.clone()).unwrap_or_default(),
            started: node.started,
            last_active: node.last_active,
            refused: false,
        });
        let level = visible(children(Some(at)), &skipped, &children);
        let last = level.len().saturating_sub(1);
        for (position, child) in level.into_iter().enumerate().rev() {
            stack.push((child, depth + 1, position == last));
        }
    }
    Some(rows)
}

fn output_box(out: &mut Vec<Line<'static>>, path: &PathBuf, width: usize, dim: Style) {
    let (content, total) = read_tail(path);
    if content.is_empty() {
        out.push(Line::from(vec![Span::raw("  "), Span::styled("No output yet", dim)]));
        return;
    }
    let lines = last_lines(&content);
    let outer = width.saturating_sub(6).max(4);
    let text = outer - 4;
    out.push(Line::from(format!("  \u{256d}{}\u{256e}", "\u{2500}".repeat(outer - 2))));
    for index in 0..OUTPUT_SLOTS {
        let line = lines.get(index).map_or(String::new(), |line| truncate(line, text));
        let pad = text.saturating_sub(line.width());
        out.push(Line::from(format!("  \u{2502} {line}{} \u{2502}", " ".repeat(pad))));
    }
    out.push(Line::from(format!("  \u{2570}{}\u{256f}", "\u{2500}".repeat(outer - 2))));
    let of = if total > content.encode_utf16().count() as u64 {
        format!(" of {}", crate::tools::files::human_bytes(total))
    } else {
        String::new()
    };
    out.push(Line::from(vec![
        Span::raw("  "),
        Span::styled(format!("Showing {} lines{of}", lines.len()), dim.add_modifier(Modifier::ITALIC)),
    ]));
}

fn read_tail(path: &PathBuf) -> (String, u64) {
    let Ok(mut file) = std::fs::File::open(path) else {
        return (String::new(), 0);
    };
    let total = file.metadata().map_or(0, |meta| meta.len());
    let start = total.saturating_sub(OUTPUT_TAIL_BYTES);
    let mut bytes = Vec::new();
    if file.seek(SeekFrom::Start(start)).is_err() || file.read_to_end(&mut bytes).is_err() {
        return (String::new(), 0);
    }
    (String::from_utf8_lossy(&bytes).into_owned(), total)
}

fn last_lines(content: &str) -> Vec<String> {
    let mut starts = Vec::new();
    let mut end = content.len();
    while starts.len() < OUTPUT_SLOTS && end > 0 {
        match content[..end].rfind('\n') {
            Some(newline) => {
                starts.push(newline + 1);
                end = newline;
            }
            None => {
                starts.push(0);
                break;
            }
        }
    }
    starts.reverse();
    let mut lines = Vec::new();
    for (index, &start) in starts.iter().enumerate() {
        let stop = starts.get(index + 1).map_or(content.len(), |next| next - 1);
        if start < stop {
            lines.push(content[start..stop].to_string());
        }
    }
    lines
}

pub(in crate::tui) fn model_label(model: &str, effort: Option<&str>) -> Option<String> {
    if model.is_empty() {
        return None;
    }
    let name = crate::model::display(model).unwrap_or_else(|| model.to_string());
    Some(match effort {
        Some(level) => format!("{name} ({})", if crate::model::EFFORT_LEVELS.contains(&level) { level } else { "high" }),
        None => name,
    })
}

fn duration(seconds: u64) -> String {
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours}h {minutes}m {seconds}s")
    } else if minutes > 0 {
        format!("{minutes}m {seconds}s")
    } else {
        format!("{seconds}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workflow(id: &str, label: &str) -> TaskInfo {
        TaskInfo {
            task_id: id.into(), run_id: format!("wf_{id}"), description: label.into(),
            task_type: "local_workflow".into(), subagent_type: None,
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, crossterm::event::KeyModifiers::NONE)
    }

    fn text(panel: &Tasks) -> Vec<String> {
        panel.lines(60, 60, Color::Cyan, &Theme::for_name_with_color_level("dark", 3), None).iter().map(|row| row.to_string()).collect()
    }

    #[test]
    fn an_mcp_task_detail_aligns_its_table_and_goes_back_on_esc() {
        use crate::mcp::background::DisplayState;
        let mut panel = Tasks::new(Vec::new(), None, Vec::new(), Vec::new());
        panel.observe_mcp(vec![TaskRow {
            id: "k12345678".into(), title: "claude.ai Fixture/job".into(), started_ms: crate::transcript::now_millis() as u64,
            server_id: Some("task-1".into()), questions: None,
            display: std::sync::Arc::new(parking_lot::Mutex::new(DisplayState {
                status: "working".into(), message: None, poll_ms: Some(200), ended_ms: None,
            })),
        }]);
        panel.key(key(KeyCode::Enter));
        let rows: Vec<String> = panel.lines(100, 100, Color::Cyan, &Theme::for_name_with_color_level("dark", 3), None).iter()
            .map(|row| row.to_string().trim_end().to_string()).collect();
        let at = rows.iter().position(|row| row.starts_with("  Status:")).unwrap_or_else(|| panic!("{rows:?}"));
        assert_eq!(rows[1..3], ["  claude.ai Fixture/job".to_string(), "  MCP task".to_string()]);
        assert_eq!(rows[at], "  Status:       working");
        assert!(rows[at + 1].starts_with("  Runtime:      ") && rows[at + 1].contains(" · checks every 200ms"), "{rows:?}");
        assert_eq!(rows[at + 2..], [
            "  Task:         k12345678".to_string(),
            "  Server task:  task-1".to_string(),
            String::new(),
            "  Runs on the server, and keeps running after you exit this session.".to_string(),
            String::new(),
            "  x to stop \u{b7} enter/space to close \u{b7} esc to go back".to_string(),
        ]);
        assert_eq!(mcp_detail_hints(true, true, 96), "x to stop \u{b7} enter to answer \u{b7} esc to go back");
        assert!(matches!(panel.key(key(KeyCode::Esc)), Outcome::Stay));
        assert!(!panel.detail);
        assert!(matches!(panel.key(key(KeyCode::Esc)), Outcome::Closed));
    }

    fn connector_task() -> TaskRow {
        use crate::mcp::background::DisplayState;
        TaskRow {
            id: "k12345678".into(), title: "claude.ai Fixture/job".into(), started_ms: crate::transcript::now_millis() as u64,
            server_id: Some("task-1".into()), questions: None,
            display: std::sync::Arc::new(parking_lot::Mutex::new(DisplayState {
                status: "working".into(), message: None, poll_ms: Some(200), ended_ms: None,
            })),
        }
    }

    #[test]
    fn stopping_an_mcp_task_from_its_details_goes_back_to_the_list() {
        let mut panel = Tasks::new(Vec::new(), None, vec![connector_task()], Vec::new());
        assert!(panel.mcp_detail());
        assert!(matches!(panel.key(key(KeyCode::Char('x'))), Outcome::StopMcp(id) if id == "k12345678"));
        assert!(matches!(panel.stopped("k12345678"), Outcome::Stay));
        let rows: Vec<String> = text(&panel).iter().map(|row| row.trim_end().to_string()).collect();
        assert_eq!(rows[1], "  Background");
        assert!(rows.contains(&"  No tasks currently running".to_string()), "{rows:?}");
        assert!(matches!(panel.key(key(KeyCode::Esc)), Outcome::Closed));
    }

    #[test]
    fn narrow_mcp_task_details_wrap_inside_the_frame() {
        let panel = Tasks::new(Vec::new(), None, vec![connector_task()], Vec::new());
        let rows: Vec<String> = panel.lines(52, 52, Color::Cyan, &Theme::for_name_with_color_level("dark", 3), None).iter()
            .map(|row| row.to_string().trim_end().to_string()).collect();
        let tail = &rows[rows.len() - 5..];
        assert_eq!(tail, [
            "  Runs on the server, and keeps running after you", "  exit this session.", "",
            "  x to stop \u{b7} enter/space to close \u{b7} esc to go", "  back",
        ]);
    }

    #[test]
    fn workflow_selection_survives_unrelated_mcp_arrival_and_shell_removal() {
        let shell = Shell { id: "shell".into(), command: "sleep 1".into(), description: None, started: Instant::now(), output: PathBuf::new() };
        let mut panel = Tasks::new(vec![shell], None, Vec::new(),
            vec![workflow("w1", "Collect"), workflow("w2", "Review\nnotes")]);
        assert!(panel.initial_workflow().is_none());
        panel.key(key(KeyCode::Down));
        panel.key(key(KeyCode::Down));

        use crate::mcp::background::DisplayState;
        panel.observe_mcp(vec![TaskRow {
            id: "mcp".into(), title: "Connector job".into(), started_ms: 1, server_id: None, questions: None,
            display: std::sync::Arc::new(parking_lot::Mutex::new(DisplayState {
                status: "running".into(), message: None, poll_ms: None, ended_ms: None,
            })),
        }]);
        panel.stopped("shell");

        assert!(text(&panel).iter().any(|row| row.contains("\u{276f}") && row.contains("Review notes")));
        assert!(matches!(panel.key(key(KeyCode::Enter)), Outcome::OpenWorkflow(id) if id == "w2"));
        assert!(matches!(panel.key(key(KeyCode::Char('x'))), Outcome::StopWorkflow(id) if id == "w2"));
        panel.stopped("w2");
        assert!(matches!(panel.key(key(KeyCode::Char('x'))), Outcome::Stay));
        assert!(matches!(panel.key(key(KeyCode::Enter)), Outcome::OpenWorkflow(id) if id == "w1"));
    }

    #[test]
    fn x_on_a_running_review_asks_before_stopping_it() {
        let progress = crate::ultrareview::ProgressCell::default();
        *progress.lock().unwrap() = Some(crate::ultrareview::Progress { stage: Some("verifying".into()), found: 3, verified: 1, refuted: 0 });
        let mut panel = Tasks::new(Vec::new(), None, Vec::new(), Vec::new()).with_reviews(vec![Review { id: "r1".into(), progress }]);
        assert!(text(&panel).iter().any(|row| row.contains("Cloud agents")));
        assert!(text(&panel).iter().any(|row| row.contains("ultrareview") && row.contains("3 found \u{b7} 1 verified")));
        assert!(matches!(panel.key(key(KeyCode::Char('x'))), Outcome::Stay));
        let asked = text(&panel);
        assert!(asked.iter().any(|row| row.contains("Stop ultrareview?")));
        assert!(asked.iter().any(|row| row.contains("No, keep running")));
        assert!(matches!(panel.key(key(KeyCode::Enter)), Outcome::Stay));
        assert!(matches!(panel.key(key(KeyCode::Char('x'))), Outcome::Stay));
        assert!(matches!(panel.key(key(KeyCode::Up)), Outcome::Stay));
        assert!(matches!(panel.key(key(KeyCode::Char('y'))), Outcome::Stay));
        assert!(matches!(panel.key(key(KeyCode::Enter)), Outcome::Stay));
        assert!(matches!(panel.key(key(KeyCode::Char('x'))), Outcome::Stay));
        assert!(matches!(panel.key(key(KeyCode::Up)), Outcome::Stay));
        assert!(matches!(panel.key(key(KeyCode::Home)), Outcome::Stay));
        assert!(text(&panel).iter().any(|row| row.trim() == "\u{276f} No, keep running"));
        assert!(matches!(panel.key(key(KeyCode::Up)), Outcome::Stay));
        assert!(matches!(panel.key(key(KeyCode::Enter)), Outcome::StopReview(id) if id == "r1"));
    }

    #[test]
    fn only_a_single_local_workflow_opens_directly() {
        let single = Tasks::new(Vec::new(), None, Vec::new(), vec![workflow("w1", "Collect")]);
        assert_eq!(single.initial_workflow(), Some("w1"));
        let multiple = Tasks::new(Vec::new(), None, Vec::new(), vec![workflow("w1", "Collect"), workflow("w2", "Review")]);
        assert!(multiple.initial_workflow().is_none());
    }

    #[test]
    fn scheduled_rows_name_loop_ticks_and_flatten_prompts() {
        let at = chrono::NaiveDateTime::default();
        let job = |id: &str, prompt: &str, recurring: bool, next_fire_at: i64| crate::tools::cron::Job {
            id: id.into(),
            cron: "*/5 * * * *".into(),
            prompt: prompt.into(),
            recurring,
            next_run: at,
            next_fire_at,
            created: at,
            durable: false,
            project: PathBuf::new(),
            state_fingerprint: String::new(),
            fingerprint: String::new(),
            untrusted: false,
        };
        let tick = Scheduled::from_job(&job("l1", crate::autonomous_loop::LOOP_FILE, true, 0), 0);
        assert_eq!(tick.label, "/loop (loop.md)");
        let once = Scheduled::from_job(&job("c1", "check\nthe\tbuild\u{7}", false, 300_000), 0);
        assert_eq!((once.label.as_str(), once.when.as_str()), ("check the build", "runs once in 5m"));
        let mut panel = Tasks::new(Vec::new(), None, Vec::new(), Vec::new()).with_session_rows(vec![tick, once], None, Vec::new());
        panel.history = History::Loaded(Vec::new());
        let rows = text(&panel);
        assert!(rows.iter().any(|row| row.contains("/loop (loop.md)")), "{rows:?}");
        assert!(rows.iter().any(|row| row.contains("check the build") && row.contains("runs once in 5m")), "{rows:?}");
        assert!(!rows.iter().any(|row| row.contains("<<loop.md>>")));
    }

    #[test]
    fn a_loop_wakeup_is_listed_as_waking_and_asks_before_it_stops() {
        let wakeup = Scheduled::from_wakeup("loop-3".into(), crate::autonomous_loop::AUTONOMOUS_DYNAMIC, 240_000, 0);
        assert_eq!((wakeup.label.as_str(), wakeup.when.as_str()), ("/loop", "wakes in 4m"));
        let file = Scheduled::from_wakeup("loop-4".into(), crate::autonomous_loop::LOOP_FILE_DYNAMIC, 30_000, 0);
        assert_eq!((file.label.as_str(), file.when.as_str()), ("/loop (loop.md)", "wakes in 30s"));
        let mut panel = Tasks::new(Vec::new(), None, Vec::new(), Vec::new()).with_session_rows(vec![wakeup], None, Vec::new());
        panel.history = History::Loaded(Vec::new());
        let rows = text(&panel);
        assert_eq!(rows[2].trim(), "1 scheduled task");
        assert!(rows.iter().any(|row| row.contains("/loop") && row.contains("wakes in 4m")), "{rows:?}");
        assert!(!rows.iter().any(|row| row.contains("<<autonomous-loop-dynamic>>")));
        assert!(matches!(panel.key(key(KeyCode::Char('x'))), Outcome::Stay));
        assert_eq!(text(&panel)[1].trim(), "Stop this scheduled task?");
        panel.key(key(KeyCode::Up));
        assert!(matches!(panel.key(key(KeyCode::Enter)), Outcome::StopScheduled(id) if id == "loop-3"));
        assert_eq!(panel.scheduled_label("loop-3").as_deref(), Some("/loop"));
    }

    #[test]
    fn the_list_groups_rows_and_a_scheduled_task_asks_before_it_stops() {
        let shell = |id: &str| Shell { id: id.into(), command: format!("run {id}"), description: None, started: Instant::now(), output: PathBuf::new() };
        let dir = std::env::temp_dir().join(format!("bg-tasks-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut panel = Tasks::new(vec![shell("a"), shell("b")], None, Vec::new(), Vec::new())
            .with_session_rows(vec![Scheduled { id: "c1".into(), label: "check the build".into(), when: "in 5m".into() }], None, Vec::new());
        panel.history = History::Loaded(Vec::new());
        let rows = text(&panel);
        assert_eq!(rows[1].trim(), "Background");
        assert_eq!(rows[2].trim(), "3 background tasks");
        assert!(rows.iter().any(|row| row.trim() == "Shells"));
        assert!(rows.iter().any(|row| row.trim() == "Scheduled"));
        assert!(rows.iter().any(|row| row.contains("Earlier in this session (0)")));
        assert_eq!(rows.last().map(|row| row.trim()), Some("x to stop \u{b7} enter to view \u{b7} esc to close"));
        let wide: Vec<String> = panel.lines(62, 60, Color::Cyan, &Theme::for_name_with_color_level("dark", 3), None).iter().map(|row| row.to_string()).collect();
        assert_eq!(wide.last().map(|row| row.trim()), Some("\u{2191}/\u{2193} to navigate \u{b7} x to stop \u{b7} enter to view \u{b7} esc to close"));
        panel.key(key(KeyCode::Down));
        panel.key(key(KeyCode::Down));
        assert!(matches!(panel.key(key(KeyCode::Char('x'))), Outcome::Stay));
        let confirm = text(&panel);
        assert_eq!(confirm[1].trim(), "Stop this scheduled task?");
        assert!(confirm.iter().any(|row| row.trim() == "\u{276f} No, keep running"));
        assert_eq!(confirm.last().map(|row| row.trim()), Some("enter to confirm \u{b7} esc to cancel"));
        assert!(matches!(panel.key(key(KeyCode::Up)), Outcome::Stay));
        assert!(matches!(panel.key(key(KeyCode::Enter)), Outcome::StopScheduled(id) if id == "c1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_empty_list_says_so_and_details_name_the_frame_keys() {
        let mut empty = Tasks::new(Vec::new(), None, Vec::new(), Vec::new());
        empty.history = History::Loaded(Vec::new());
        let rows = text(&empty);
        assert!(rows.iter().any(|row| row.trim() == "No tasks currently running"));
        assert!(rows.iter().any(|row| row.contains("Earlier in this session (0)")));
        let shell = Shell { id: "s".into(), command: "npm test".into(), description: None, started: Instant::now(), output: PathBuf::new() };
        let detail = Tasks::new(vec![shell], None, Vec::new(), Vec::new());
        let rows = text(&detail);
        assert_eq!(rows[1].trim(), "npm test");
        assert_eq!(rows[2].trim(), "shell");
        assert_eq!(rows.last().map(|row| row.trim()), Some("x to stop \u{b7} enter/space to close \u{b7} esc to close"));
    }

    #[test]
    fn an_agent_detail_names_its_model_and_effort() {
        let task = |effort: Option<&str>| Subtask {
            id: "a1".into(),
            label: "/review".into(),
            prompt: "look".into(),
            started: Instant::now(),
            model: "claude-opus-4-8".into(),
            effort: effort.map(str::to_string),
            agent_type: String::new(),
            tokens: 0,
            tool_uses: 0,
        };
        let theme = crate::tui::markdown::Theme::for_name("dark");
        let title = |effort: Option<&str>| {
            let tasks = Tasks::new(Vec::new(), Some(task(effort)), Vec::new(), Vec::new());
            let lines = tasks.lines(100, 100, Color::Reset, &theme, None);
            lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>()).find(|row| row.contains("Completed")).unwrap_or_default()
        };
        let name = crate::model::display("claude-opus-4-8").expect("a catalog name");
        assert!(title(Some("xhigh")).contains(&format!("0s \u{b7} {name} (xhigh)")), "{}", title(Some("xhigh")));
        assert!(title(None).contains(&format!("0s \u{b7} {name}")));
        assert!(!title(None).contains('('));
        assert_eq!(model_label("claude-opus-4-8", Some("turbo")), Some(format!("{name} (high)")));
        assert_eq!(model_label("my-proxy-model", None).as_deref(), Some("my-proxy-model"));
    }

    #[test]
    fn an_agent_detail_names_its_type_tokens_and_tools() {
        let task = |tokens: u64, tool_uses: u64| Subtask {
            id: "a1".into(),
            label: "fix-the-bug".into(),
            prompt: "fix the bug".into(),
            started: Instant::now(),
            model: String::new(),
            effort: None,
            agent_type: "general-purpose".into(),
            tokens,
            tool_uses,
        };
        let theme = crate::tui::markdown::Theme::for_name("dark");
        let title = |tokens: u64, tool_uses: u64| {
            let tasks = Tasks::new(Vec::new(), Some(task(tokens, tool_uses)), Vec::new(), Vec::new());
            let lines = tasks.lines(100, 100, Color::Reset, &theme, None);
            lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>()).find(|row| row.contains("Completed")).unwrap_or_default()
        };
        assert!(title(12_345, 3).contains("Completed \u{b7} general-purpose \u{b7} 0s \u{b7} 12.3k tokens \u{b7} 3 tools"), "{}", title(12_345, 3));
        assert!(title(900, 1).ends_with("0s \u{b7} 900 tokens \u{b7} 1 tool"), "{}", title(900, 1));
        assert!(title(0, 0).ends_with("general-purpose \u{b7} 0s"), "{}", title(0, 0));
    }

    #[test]
    fn left_goes_back_to_the_list_or_closes_a_detail_opened_on_its_own() {
        let shell = |id: &str| Shell { id: id.into(), command: format!("run {id}"), description: None, started: Instant::now(), output: PathBuf::new() };
        let mut single = Tasks::new(vec![shell("a")], None, Vec::new(), Vec::new());
        assert!(single.detail);
        assert!(matches!(single.key(key(KeyCode::Left)), Outcome::Closed));
        let mut listed = Tasks::new(vec![shell("a"), shell("b")], None, Vec::new(), Vec::new());
        assert!(!listed.detail);
        assert!(matches!(listed.key(key(KeyCode::Enter)), Outcome::Stay));
        assert!(listed.detail);
        assert!(matches!(listed.key(key(KeyCode::Left)), Outcome::Stay));
        assert!(!listed.detail, "Left goes back to the list");
    }

    #[test]
    fn the_goal_is_listed_and_asks_before_it_stops() {
        let goal = Goal { condition: "all tests pass".into(), state: GoalState::Waiting };
        let mut panel = Tasks::new(Vec::new(), None, Vec::new(), Vec::new()).with_session_rows(Vec::new(), Some(goal), Vec::new());
        panel.history = History::Loaded(Vec::new());
        let rows = text(&panel);
        assert!(rows.iter().any(|row| row.trim() == "Goal"), "{rows:?}");
        assert!(rows.iter().any(|row| row.contains("all tests pass") && row.contains("waiting")), "{rows:?}");
        assert!(matches!(panel.key(key(KeyCode::Char('x'))), Outcome::Stay));
        let confirm = text(&panel);
        assert_eq!(confirm[1].trim(), "Stop the goal?");
        assert!(confirm.iter().any(|row| row.contains("all tests pass")));
        assert!(matches!(panel.key(key(KeyCode::Up)), Outcome::Stay));
        assert!(matches!(panel.key(key(KeyCode::Enter)), Outcome::StopGoal));
    }

    #[test]
    fn a_screen_reader_reads_the_rows_by_number_with_their_state_labels() {
        use crate::mcp::background::DisplayState;
        crate::terminal_io::screen_reader::tag_labels(true);
        crate::tui::panel::set_screen_reader(Some(true));
        let goal = Goal { condition: "all tests pass".into(), state: GoalState::Waiting };
        let mut panel = Tasks::new(Vec::new(), None, Vec::new(), vec![workflow("w1", "Collect"), workflow("w2", "Review")])
            .with_session_rows(Vec::new(), Some(goal), Vec::new());
        panel.history = History::Loaded(Vec::new());
        panel.observe_mcp(vec![TaskRow {
            id: "mcp".into(), title: "Connector job".into(), started_ms: 1, server_id: None, questions: None,
            display: std::sync::Arc::new(parking_lot::Mutex::new(DisplayState {
                status: "cancelled".into(), message: None, poll_ms: None, ended_ms: Some(2),
            })),
        }]);
        let rows = text(&panel);
        let row = |needle: &str| rows.iter().find(|row| row.contains(needle)).unwrap_or_else(|| panic!("{needle:?} in {rows:?}")).trim().to_string();
        let connector = row("Connector job");
        let goal = row("all tests pass");
        let review = row("Review");
        let history = row("Earlier in this session");
        let prompt = row("Select with numbers");
        for c in review.split('.').next().unwrap().chars() {
            assert!(matches!(panel.key(key(KeyCode::Char(c))), Outcome::Stay));
        }
        let opened = panel.key(key(KeyCode::Enter));
        crate::tui::panel::set_screen_reader(None);
        crate::terminal_io::screen_reader::tag_labels(false);
        assert!(connector.ends_with(". stopped: Connector job, cancelled"), "{rows:?}");
        assert!(goal.ends_with(". all tests pass, waiting"), "{rows:?}");
        assert!(review.ends_with(". running: Review, running"), "{rows:?}");
        assert!(history.ends_with("5. Earlier in this session"), "{rows:?}");
        assert_eq!(prompt, "Select with numbers [1-5]. Then Enter to submit:");
        assert!(matches!(opened, Outcome::OpenWorkflow(id) if id == "w2"));
    }

    #[test]
    fn recorded_subagents_form_a_tree() {
        let dir = std::env::temp_dir().join(format!("bg-tasks-tree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let write = |id: &str, meta: serde_json::Value, stamp: &str| {
            std::fs::write(dir.join(format!("agent-{id}.jsonl")), format!("{{\"timestamp\":\"{stamp}\"}}\n")).unwrap();
            std::fs::write(dir.join(format!("agent-{id}.meta.json")), meta.to_string()).unwrap();
        };
        write("a1", serde_json::json!({"agentType": "Explore", "description": "Scan repo"}), "2026-01-01T00:00:00Z");
        write("a2", serde_json::json!({"agentType": "Plan", "description": "Plan it", "parentAgentId": "a1"}), "2026-01-01T00:01:00Z");
        write("a3", serde_json::json!({"agentType": "Explore", "parentAgentId": "a1"}), "2026-01-01T00:02:00Z");
        write("obs", serde_json::json!({"isObserver": true}), "2026-01-01T00:00:30Z");
        let rows = read_recorded(&dir, &[]).unwrap();
        let labels: Vec<&str> = rows.iter().map(|row| row.label.as_str()).collect();
        assert_eq!(labels, ["Scan repo", "\u{251c} Plan it", "\u{2514} a3"]);
        let skipped = read_recorded(&dir, &["a1".into()]).unwrap();
        assert_eq!(skipped.iter().map(|row| row.label.as_str()).collect::<Vec<_>>(), ["Plan it", "a3"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_recorded_subagent_reopens_in_its_transcript_view_or_says_it_cannot() {
        let recorded = |id: &str, label: &str, agent_type: Option<&str>, name: Option<&str>| Recorded {
            id: id.into(),
            label: label.into(),
            typed: agent_type.is_some(),
            stopped: false,
            kind: name.map(|name| format!("@{name}")).or(agent_type.map(str::to_string)).unwrap_or_default(),
            name: name.or(agent_type).unwrap_or_default().into(),
            started: None,
            last_active: None,
            refused: false,
        };
        let mut panel = Tasks::new(Vec::new(), None, Vec::new(), Vec::new());
        panel.history = History::Loaded(vec![
            recorded("a1", "Scan repo", Some("Explore"), Some("scout")),
            recorded("a2", "Old helper", None, None),
        ]);
        assert!(text(&panel).iter().any(|row| row.contains("Earlier in this session (2)")));
        assert!(matches!(panel.key(key(KeyCode::Enter)), Outcome::Stay));
        let rows = text(&panel);
        assert!(rows.iter().any(|row| row.contains("\u{276f}") && row.contains("Scan repo") && row.contains("@scout")), "{rows:?}");
        assert!(rows.last().is_some_and(|row| row.contains("enter to view")), "{rows:?}");
        assert!(matches!(panel.key(key(KeyCode::Enter)), Outcome::ViewAgent { id, name } if id == "a1" && name == "scout"));
        panel.refuse("a1");
        let rows = text(&panel);
        assert!(rows.iter().any(|row| row.contains("Scan repo") && row.contains("cannot be opened")), "{rows:?}");
        assert!(!rows.last().is_some_and(|row| row.contains("enter to view")), "{rows:?}");
        panel.key(key(KeyCode::Down));
        assert!(matches!(panel.key(key(KeyCode::Enter)), Outcome::Stay));
        assert!(text(&panel).iter().any(|row| row.contains("Old helper") && row.contains("cannot be opened")));
    }

    #[test]
    fn forks_of_this_session_list_by_state() {
        let jobs = std::env::temp_dir().join(format!("bg-tasks-forks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&jobs);
        let write = |id: &str, state: serde_json::Value| {
            std::fs::create_dir_all(jobs.join(id)).unwrap();
            std::fs::write(jobs.join(id).join("state.json"), state.to_string()).unwrap();
        };
        let parent = "11111111-2222-3333-4444-555555555555";
        write("aaaa1111", serde_json::json!({"forkParentSessionId": parent, "name": "fix ⑂ write tests", "state": "done", "tempo": "idle"}));
        write("bbbb2222", serde_json::json!({"forkParentSessionId": parent, "state": "working", "tempo": "blocked"}));
        write("cccc3333", serde_json::json!({"forkParentSessionId": parent, "name": "watch", "state": "done", "tempo": "idle", "selfWake": true}));
        write("dddd4444", serde_json::json!({"forkParentSessionId": "someone-else", "name": "other", "state": "working"}));
        let forks = forks_in(&jobs, parent, &[], "99999999");
        let rows: Vec<(&str, &str, &ForkState)> = forks.iter().map(|fork| (fork.id.as_str(), fork.label.as_str(), &fork.state)).collect();
        assert_eq!(rows, [
            ("bbbb2222", "bbbb2222", &ForkState::NeedsInput),
            ("cccc3333", "watch", &ForkState::Working),
            ("aaaa1111", "write tests", &ForkState::Settled { state: "done".into(), ending: Ending::Success }),
        ]);
        let _ = std::fs::remove_dir_all(&jobs);
    }

    #[test]
    fn forks_of_earlier_sessions_in_the_run_list_after_the_one_this_was_forked_from() {
        let jobs = std::env::temp_dir().join(format!("bg-tasks-lineage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&jobs);
        let write = |id: &str, state: serde_json::Value| {
            std::fs::create_dir_all(jobs.join(id)).unwrap();
            std::fs::write(jobs.join(id).join("state.json"), state.to_string()).unwrap();
        };
        let (first, second, current) = ("first", "second", "current");
        write("aaaa1111", serde_json::json!({"forkParentSessionId": first, "name": "from first", "state": "working"}));
        write("bbbb2222", serde_json::json!({"forkParentSessionId": second, "name": "from second", "state": "working"}));
        write("cccc3333", serde_json::json!({"forkParentSessionId": current, "name": "from current", "state": "working"}));
        let earlier = [first.to_string(), second.to_string()];
        let labels = |own_job: &str| -> Vec<String> {
            let mut labels: Vec<String> = forks_in(&jobs, current, &earlier, own_job).into_iter().map(|fork| fork.label).collect();
            labels.sort();
            labels
        };
        assert_eq!(labels("99999999"), ["from current", "from first", "from second"]);
        write("dddd4444", serde_json::json!({"forkParentSessionId": first, "name": "me", "state": "working"}));
        assert_eq!(labels("dddd4444"), ["from current", "from second"]);
        let _ = std::fs::remove_dir_all(&jobs);
    }
}
