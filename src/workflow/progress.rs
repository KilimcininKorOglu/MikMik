use std::collections::BTreeMap;
use std::sync::{atomic::{AtomicBool, AtomicU8, Ordering}, Arc, Mutex, MutexGuard};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::history::now_ms;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum AgentAction {
    Skip = 1,
    Retry = 2,
}

const ACTIVE: u8 = 0;
const FINISHED: u8 = 3;
pub(super) const MAX_AGENT_ATTEMPTS: u8 = 6;

#[derive(Default)]
pub(crate) struct Attempt {
    state: AtomicU8,
    pub(crate) abort: Arc<AtomicBool>,
}

impl Attempt {
    fn request(&self, action: AgentAction) -> bool {
        if self.state.compare_exchange(ACTIVE, action as u8, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            return false;
        }
        self.abort.store(true, Ordering::SeqCst);
        true
    }

    fn request_skip(&self) -> bool {
        self.state.load(Ordering::SeqCst) == AgentAction::Skip as u8
            || (!self.abort.load(Ordering::SeqCst) && self.request(AgentAction::Skip))
    }

    pub(crate) fn claim_result(&self) -> bool {
        self.state.compare_exchange(ACTIVE, FINISHED, Ordering::SeqCst, Ordering::SeqCst).is_ok()
    }

    pub(super) fn settle(&self) -> Option<AgentAction> {
        match self.state.swap(FINISHED, Ordering::SeqCst) {
            1 => Some(AgentAction::Skip),
            2 => Some(AgentAction::Retry),
            _ => None,
        }
    }
}

fn first_attempt() -> u8 { 1 }
fn first(n: &u8) -> bool { *n == 1 }
fn unset(value: &bool) -> bool { !value }

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Rows {
    pub phases: Vec<String>,
    pub agents: BTreeMap<usize, Agent>,
    #[serde(default)]
    pub planned: usize,
}

impl Rows {
    pub fn usage(&self) -> (u64, u64) {
        self.agents.values().fold((0u64, 0u64), |(tokens, calls), agent| {
            (tokens.saturating_add(agent.tokens), calls.saturating_add(agent.tool_calls))
        })
    }

    pub(super) fn skipped(&self) -> usize {
        self.agents.values().filter(|agent| agent.skipped).count()
    }

    pub(crate) fn phase_views(&self) -> Vec<PhaseView> {
        let mut groups: Vec<(usize, String, Vec<usize>)> = Vec::new();
        if self.agents.values().any(|agent| agent.phase_index.is_some()) {
            for (&index, agent) in &self.agents {
                let key = agent.phase_index.map_or(0, |phase| phase + 1);
                match groups.iter_mut().find(|(group, ..)| *group == key) {
                    Some((.., agents)) => agents.push(index),
                    None => {
                        let title = key.checked_sub(1).and_then(|phase| self.phases.get(phase)).cloned().unwrap_or_else(|| format!("Phase {key}"));
                        groups.push((key, title, vec![index]));
                    }
                }
            }
            groups.sort_by_key(|(key, ..)| *key);
        }
        let fold = |text: &str| text.trim().to_lowercase();
        let matches = |declared: &str, group: &str| {
            let (declared, group) = (fold(declared), fold(group));
            if declared.is_empty() || group.is_empty() { declared == group } else { declared.starts_with(&group) || group.starts_with(&declared) }
        };
        let mut taken = vec![false; groups.len()];
        let mut views = Vec::new();
        for declared in self.phases.iter().take(self.planned) {
            let found = groups.iter().enumerate().position(|(at, (_, title, _))| !taken[at] && matches(declared, title));
            views.push(match found {
                Some(at) => {
                    taken[at] = true;
                    self.view(&groups[at].1, &groups[at].2)
                }
                None => PhaseView { title: declared.clone(), status: PhaseStatus::NotStarted, agents: Vec::new(), done: 0 },
            });
        }
        for (at, (_, title, agents)) in groups.iter().enumerate() {
            if !taken[at] { views.push(self.view(title, agents)); }
        }
        if views.is_empty() && !self.agents.is_empty() {
            let all: Vec<usize> = self.agents.keys().copied().collect();
            views.push(self.view("Agents", &all));
        }
        views
    }

    fn view(&self, title: &str, agents: &[usize]) -> PhaseView {
        let state = |index: &usize| self.agents.get(index);
        let done = agents.iter().filter_map(state).filter(|agent| agent.state == State::Done).count();
        let failed = agents.iter().filter_map(state)
            .filter(|agent| agent.state == State::Error || agent.state == State::Stopped && agent.skipped).count();
        let status = if agents.is_empty() || done + failed < agents.len() {
            PhaseStatus::Running
        } else if failed > 0 {
            PhaseStatus::Failed
        } else {
            PhaseStatus::Done
        };
        PhaseView { title: title.to_string(), status, agents: agents.to_vec(), done }
    }

    pub(crate) fn agent_totals(views: &[PhaseView], scheduled: usize) -> (usize, usize) {
        let done = views.iter().map(|view| view.done).sum::<usize>();
        let listed = views.iter().map(|view| view.agents.len()).sum::<usize>();
        (done, scheduled.max(listed).max(done))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PhaseStatus {
    NotStarted,
    Running,
    Done,
    Failed,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PhaseView {
    pub title: String,
    pub status: PhaseStatus,
    pub agents: Vec<usize>,
    pub done: usize,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum State {
    Queued,
    Running,
    Done,
    Error,
    Stopped,
}

impl State {
    fn active(self) -> bool {
        matches!(self, Self::Queued | Self::Running)
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Agent {
    pub label: String,
    pub phase_index: Option<usize>,
    pub state: State,
    pub agent_id: Option<String>,
    pub queued_at: u64,
    pub started_at: Option<u64>,
    pub last_progress_at: u64,
    pub tokens: u64,
    pub tool_calls: u64,
    pub cached: bool,
    #[serde(default = "first_attempt", skip_serializing_if = "first")]
    pub attempt: u8,
    #[serde(default, skip_serializing_if = "unset")]
    pub skipped: bool,
    #[serde(skip)]
    base_usage: (u64, u64),
    #[serde(skip)]
    control: Option<Arc<Attempt>>,
}

impl Agent {
    pub(crate) fn controllable(&self) -> bool {
        self.state == State::Running && self.control.as_ref().is_some_and(|attempt| attempt.state.load(Ordering::SeqCst) == ACTIVE)
    }

    fn accrue(&mut self, tokens: u64, calls: u64) {
        self.tokens = self.tokens.max(self.base_usage.0.saturating_add(tokens));
        self.tool_calls = self.tool_calls.max(self.base_usage.1.saturating_add(calls));
    }
}

pub(crate) struct Tracker {
    pub session: String,
    rows: Mutex<(Rows, bool)>,
    limit_wait: Mutex<Option<super::limit_wait::Status>>,
}

fn label(text: &str) -> String {
    text.trim().chars().filter(|ch| !ch.is_control()).take(128).collect()
}

fn phase(rows: &mut Rows, title: &str) -> Option<usize> {
    let title = label(title);
    if title.is_empty() { return None; }
    if let Some(index) = rows.phases.iter().position(|phase| phase == &title) {
        return Some(index);
    }
    if rows.phases.len() == 256 { return None; }
    let index = rows.phases.len();
    rows.phases.push(title);
    Some(index)
}

impl Tracker {
    pub(super) fn new(session: &str, phases: Option<&[Value]>) -> Self {
        let mut rows = Rows::default();
        for title in phases.into_iter().flatten().filter_map(|phase| phase.get("title").and_then(Value::as_str)) {
            phase(&mut rows, title);
        }
        rows.planned = rows.phases.len();
        Self { session: session.to_string(), rows: Mutex::new((rows, false)), limit_wait: Mutex::new(None) }
    }

    pub(crate) fn limit_wait(&self) -> Option<super::limit_wait::Status> {
        *self.limit_wait.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub(super) fn set_limit_wait(&self, status: Option<super::limit_wait::Status>) {
        let sealed = self.lock().1;
        *self.limit_wait.lock().unwrap_or_else(|error| error.into_inner()) = status.filter(|_| !sealed);
    }

    fn lock(&self) -> MutexGuard<'_, (Rows, bool)> {
        self.rows.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub fn read<R>(&self, read: impl FnOnce(&Rows) -> R) -> R {
        read(&self.lock().0)
    }

    pub(super) fn phase(&self, title: &str) -> Option<usize> {
        let mut rows = self.lock();
        if rows.1 { return None; }
        phase(&mut rows.0, title)
    }

    pub(super) fn queue(&self, index: usize, current_phase: Option<usize>, opts: &Value) {
        let mut rows = self.lock();
        if rows.1 { return; }
        let phase_index = opts.get("phase").and_then(Value::as_str)
            .and_then(|title| phase(&mut rows.0, title)).or(current_phase);
        let label = opts.get("label").and_then(Value::as_str).map(label).filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("Agent {}", index + 1));
        let now = now_ms();
        rows.0.agents.insert(index, Agent {
            label, phase_index, state: State::Queued, agent_id: None, queued_at: now,
            started_at: None, last_progress_at: now, tokens: 0, tool_calls: 0, cached: false,
            attempt: 1, skipped: false, base_usage: (0, 0), control: None,
        });
    }

    fn update(&self, index: usize, update: impl FnOnce(&mut Agent, u64)) {
        let mut rows = self.lock();
        if rows.1 { return; }
        if let Some(agent) = rows.0.agents.get_mut(&index).filter(|agent| agent.state.active()) {
            let now = now_ms().max(agent.last_progress_at);
            update(agent, now);
            agent.last_progress_at = now;
        }
    }

    pub(crate) fn started(&self, index: usize, agent_id: &str, attempt: Arc<Attempt>) {
        self.update(index, |agent, now| {
            agent.state = State::Running;
            agent.agent_id = Some(agent_id.to_string());
            agent.started_at = Some(now);
            agent.control = Some(attempt);
        });
    }

    pub(crate) fn usage(&self, index: usize, tokens: u64, tool_calls: u64) {
        self.update(index, |agent, _| agent.accrue(tokens, tool_calls));
    }

    pub(super) fn request(&self, index: usize, id: &str, action: AgentAction) -> bool {
        let rows = self.lock();
        !rows.1 && rows.0.agents.get(&index).is_some_and(|agent| {
            agent.agent_id.as_deref() == Some(id) && agent.controllable()
                && agent.control.as_ref().is_some_and(|attempt| attempt.request(action))
        })
    }

    pub(super) fn stop_agent(&self, id: &str, caller: Option<&str>, run_stopping: bool) -> Option<anyhow::Result<String>> {
        let rows = self.lock();
        let (agent, attempt) = rows.0.agents.values().find_map(|agent| {
            if agent.agent_id.as_deref() != Some(id) { return None; }
            Some((agent, agent.control.as_ref()?))
        })?;
        Some(if let Some(caller) = caller {
            Err(anyhow::anyhow!("The main session or the user can stop workflow agent {id}; agent {caller} cannot stop it."))
        } else if run_stopping || !attempt.request_skip() {
            Err(anyhow::anyhow!("Workflow agent {id} is already ending. If the workflow retries it, the retry has a new ID."))
        } else {
            Ok(agent.label.clone())
        })
    }

    pub(super) fn retry(&self, index: usize) {
        self.update(index, |agent, now| {
            agent.state = State::Queued;
            agent.agent_id = None;
            agent.started_at = None;
            agent.queued_at = now;
            agent.control = None;
            agent.attempt += 1;
            agent.base_usage = (agent.tokens, agent.tool_calls);
        });
    }

    pub(super) fn skip(&self, index: usize) {
        self.update(index, |agent, _| {
            agent.state = State::Stopped;
            agent.skipped = true;
            agent.control = None;
        });
    }

    pub(super) fn done(&self, index: usize, usage: Option<(u64, u64)>) {
        self.update(index, |agent, now| {
            agent.state = State::Done;
            agent.control = None;
            if let Some((tokens, tool_calls)) = usage {
                agent.accrue(tokens, tool_calls);
            } else {
                agent.cached = true;
                agent.started_at = Some(now);
            }
        });
    }

    pub(super) fn failed(&self, index: usize, stopped: bool) {
        self.update(index, |agent, _| {
            agent.state = if stopped { State::Stopped } else { State::Error };
            agent.control = None;
        });
    }

    pub(super) fn seal(&self, stopped: bool) {
        let mut rows = self.lock();
        rows.1 = true;
        *self.limit_wait.lock().unwrap_or_else(|error| error.into_inner()) = None;
        let now = now_ms();
        for agent in rows.0.agents.values_mut().filter(|agent| agent.state.active()) {
            agent.state = if stopped { State::Stopped } else { State::Error };
            agent.control = None;
            agent.last_progress_at = agent.last_progress_at.max(now);
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn terminal_rows_keep_phase_order_and_account_for_interrupted_work() {
        let tracker = Tracker::new("fixture", None);
        let collecting = tracker.phase("Collect");
        tracker.queue(0, collecting, &json!({"label":"Read notes"}));
        tracker.started(0, "local-first", Arc::new(Attempt::default()));
        tracker.usage(0, 12, 1);
        tracker.done(0, Some((30, 2)));
        tracker.queue(1, collecting, &json!({"label":"Write summary", "phase":"Review"}));
        tracker.started(1, "local-second", Arc::new(Attempt::default()));
        tracker.usage(1, 7, 1);
        tracker.usage(1, 5, 0);
        tracker.seal(true);
        tracker.done(1, Some((100, 8)));
        tracker.read(|rows| {
            assert_eq!(rows.phases, ["Collect", "Review"]);
            let first = &rows.agents[&0];
            let second = &rows.agents[&1];
            assert_eq!((first.phase_index, first.state), (Some(0), State::Done));
            assert_eq!((second.phase_index, second.state), (Some(1), State::Stopped));
            assert_eq!(rows.usage(), (37, 3));
            assert!(second.started_at >= Some(second.queued_at));
            assert!(Some(second.last_progress_at) >= second.started_at);
        });
    }

    #[test]
    fn retry_and_skip_are_bound_to_one_unsettled_attempt() {
        let tracker = Tracker::new("fixture", None);
        let first = Arc::new(Attempt::default());
        let sibling = Arc::new(Attempt::default());
        tracker.queue(0, None, &json!({"label":"Review"}));
        tracker.queue(1, None, &json!({"label":"Sibling"}));
        tracker.started(0, "first-attempt", first.clone());
        tracker.started(1, "sibling", sibling.clone());
        tracker.usage(0, 7, 2);
        assert!(!tracker.request(0, "sibling", AgentAction::Skip));
        assert!(tracker.request(0, "first-attempt", AgentAction::Retry));
        assert!(!tracker.request(0, "first-attempt", AgentAction::Skip));
        assert!(first.abort.load(Ordering::SeqCst));
        assert!(!sibling.abort.load(Ordering::SeqCst));
        assert!(!first.claim_result());
        assert_eq!(first.settle(), Some(AgentAction::Retry));
        tracker.retry(0);
        let next = Arc::new(Attempt::default());
        tracker.started(0, "next-attempt", next.clone());
        tracker.usage(0, 4, 1);
        assert!(!tracker.request(0, "first-attempt", AgentAction::Skip));
        assert!(sibling.claim_result());
        assert!(!tracker.request(1, "sibling", AgentAction::Retry));
        assert!(tracker.request(0, "next-attempt", AgentAction::Skip));
        assert_eq!(next.settle(), Some(AgentAction::Skip));
        tracker.skip(0);
        tracker.done(1, Some((20, 3)));
        tracker.read(|rows| {
            assert!(rows.agents[&0].skipped);
            assert_eq!(rows.agents[&0].attempt, 2);
            assert_eq!(rows.agents[&0].state, State::Stopped);
            assert_eq!(rows.agents[&1].state, State::Done);
            assert_eq!(rows.usage(), (31, 6));
        });
    }

    #[test]
    fn declared_phases_take_only_the_agent_groups_that_match_them() {
        let tracker = Tracker::new("fixture", Some(&[json!({"title":"First"}), json!({"title":"Second"})]));
        tracker.queue(0, None, &json!({"label":"one"}));
        tracker.done(0, Some((11, 0)));
        tracker.queue(1, None, &json!({"label":"two"}));
        tracker.read(|rows| {
            let views = rows.phase_views();
            assert_eq!(views.iter().map(|view| (view.title.as_str(), view.status, view.agents.len())).collect::<Vec<_>>(),
                [("First", PhaseStatus::NotStarted, 0), ("Second", PhaseStatus::NotStarted, 0)]);
            assert_eq!(Rows::agent_totals(&views, rows.agents.len()), (0, 2));
        });

        let tracker = Tracker::new("fixture", Some(&[json!({"title":"Collect "}), json!({"title":"Review"})]));
        let review = tracker.phase("review notes");
        tracker.queue(0, review, &json!({"label":"read"}));
        tracker.done(0, Some((5, 1)));
        tracker.queue(1, None, &json!({"label":"loose"}));
        let extra = tracker.phase("Publish");
        tracker.queue(2, extra, &json!({"label":"post"}));
        tracker.failed(2, false);
        tracker.read(|rows| {
            let views = rows.phase_views();
            let shown: Vec<_> = views.iter().map(|view| (view.title.as_str(), view.status, view.agents.clone(), view.done)).collect();
            assert_eq!(shown, [
                ("Collect", PhaseStatus::NotStarted, vec![], 0),
                ("review notes", PhaseStatus::Done, vec![0], 1),
                ("Phase 0", PhaseStatus::Running, vec![1], 0),
                ("Publish", PhaseStatus::Failed, vec![2], 0),
            ]);
            assert_eq!(Rows::agent_totals(&views, rows.agents.len()), (1, 3));
        });
    }
}
