pub mod print;

use crate::util::string_enum;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub const CHECK_EVERY: Duration = Duration::from_millis(200);
pub const MOVED_RESULT_ROUNDS: u32 = 8;
pub const GRACE_ROUNDS: u32 = 2;
pub const OPENING_WINDOW: Duration = Duration::from_millis(5000);

const EXIT_PLAN_MODE: &str = "ExitPlanMode";
const SEND_USER_FILE: &str = "SendUserFile";
pub const PREAMBLE: &str = ":preamble-";

pub fn owning_call(tool_use_id: &str) -> &str {
    tool_use_id.find(PREAMBLE).map_or(tool_use_id, |at| &tool_use_id[..at])
}

pub fn shells_of(agent: Option<&str>) -> Vec<Shell> {
    crate::tools::bash::foreground_commands_of(agent)
        .into_iter()
        .map(|tool_use_id| {
            let inner = tool_use_id.contains(PREAMBLE);
            Shell { tool_use_id, own: !inner, inner }
        })
        .collect()
}

pub fn move_shells(shells: &[Shell]) -> Vec<String> {
    shells
        .iter()
        .filter(|shell| crate::tools::bash::move_command_for_message(&shell.tool_use_id))
        .map(|shell| owning_call(&shell.tool_use_id).to_string())
        .collect()
}

pub fn move_holders(host: &mut dyn Host) {
    if !host.turn().running_unstopped() || host.backgrounding_disabled() {
        return;
    }
    let open = open_map(&host.open_calls());
    let shells = holding_shells(host.shells(), &open);
    host.move_shells(&shells);
    for agent in holding_agents(host.agents(), &open).iter().filter(|agent| movable_agent(&open, agent)) {
        host.move_agent(agent);
    }
}

static CUT: AtomicBool = AtomicBool::new(false);

pub fn mark_cut() {
    CUT.store(true, Ordering::SeqCst);
}

pub fn cut_pending() -> bool {
    CUT.load(Ordering::SeqCst)
}

pub fn take_cut() -> bool {
    CUT.swap(false, Ordering::SeqCst)
}

static SCREENED_ROWS: std::sync::Mutex<Vec<(String, Vec<crate::hooks::HookAttachment>)>> = std::sync::Mutex::new(Vec::new());

pub fn hand_screened(uuid: &str, rows: Vec<crate::hooks::HookAttachment>) {
    let mut screened = SCREENED_ROWS.lock().unwrap_or_else(|error| error.into_inner());
    screened.retain(|(held, _)| held != uuid);
    screened.push((uuid.to_string(), rows));
}

pub fn withdraw_screened(uuid: &str) {
    take_screened(uuid);
}

pub fn take_screened(uuid: &str) -> Vec<crate::hooks::HookAttachment> {
    let mut screened = SCREENED_ROWS.lock().unwrap_or_else(|error| error.into_inner());
    match screened.iter().position(|(held, _)| held == uuid) {
        Some(at) => screened.remove(at).1,
        None => Vec::new(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Priority {
    Now,
    Next,
    Later,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Prompt,
    Bash,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Queued {
    pub uuid: String,
    pub mine: bool,
    pub priority: Priority,
    pub mode: Mode,
    pub typed: bool,
    pub ended_by_hook: bool,
    pub screening: bool,
    pub waits_out: bool,
}

string_enum! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Head {
        EndedByHook = "ended_by_hook",
        NotReady = "not_ready",
        BehindEarlier = "behind_earlier",
        Deliverable = "deliverable",
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadOf {
    pub head: Head,
    pub uuid: String,
    pub priority: Priority,
}

pub fn head(queue: &[Queued], held: &dyn Fn(&str) -> bool, fold_in_flight: &dyn Fn(&str) -> bool, fold_suspended: bool) -> Option<HeadOf> {
    let at = queue.iter().position(|item| held(&item.uuid) && item.priority != Priority::Now)?;
    let first = &queue[at];
    let priority = if first.priority == Priority::Later { Priority::Later } else { Priority::Next };
    let of = |head| Some(HeadOf { head, uuid: first.uuid.clone(), priority });
    if first.ended_by_hook {
        return of(Head::EndedByHook);
    }
    let ahead = &queue[..at];
    if queue.iter().any(|item| item.screening && item.mine)
        || fold_in_flight(&first.uuid)
        || fold_suspended
        || ahead.iter().any(|item| item.priority == Priority::Now && item.mine)
    {
        return of(Head::NotReady);
    }
    if ahead.iter().any(|item| item.mine && matches!(item.mode, Mode::Prompt | Mode::Bash) && !item.waits_out) {
        return of(Head::BehindEarlier);
    }
    of(Head::Deliverable)
}

string_enum! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Wait {
        HeldByDialog = "held_by_dialog",
        NotReady = "not_ready",
        BehindEarlier = "behind_earlier",
        Compacting = "compacting",
        MovedResult = "moved_result",
        UnmovableGrace = "unmovable_grace",
        NotSampling = "not_sampling",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    StandBy,
    Wait(Wait),
    Background,
    Interrupt,
    Cancel,
}

impl Action {
    fn as_str(self) -> String {
        match self {
            Action::StandBy => "stand_by".into(),
            Action::Wait(reason) => format!("wait {}", reason.as_str()),
            Action::Background => "background".into(),
            Action::Interrupt => "interrupt".into(),
            Action::Cancel => "cancel".into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Evidence {
    pub head: Head,
    pub has_fold_taken_prompt: bool,
    pub is_local_turn_active: bool,
    pub is_local_turn_running: bool,
    pub is_held_by_dialog: bool,
    pub holder_count: usize,
    pub unmovable_holder_count: usize,
    pub is_executing: bool,
    pub is_awaiting_moved_result: bool,
    pub is_backgrounding_disabled: bool,
    pub is_compacting: bool,
    pub is_unmovable_grace_over: bool,
    pub is_main_request_in_flight: bool,
}

pub fn decide(e: &Evidence) -> Action {
    if e.head == Head::EndedByHook || e.has_fold_taken_prompt || !e.is_local_turn_active {
        return Action::StandBy;
    }
    if e.is_held_by_dialog {
        return Action::Wait(Wait::HeldByDialog);
    }
    if e.head == Head::NotReady || !e.is_local_turn_running {
        return Action::Wait(Wait::NotReady);
    }
    if e.head == Head::BehindEarlier {
        return Action::Wait(Wait::BehindEarlier);
    }
    if e.holder_count > e.unmovable_holder_count {
        return Action::Background;
    }
    if e.is_compacting {
        return Action::Wait(Wait::Compacting);
    }
    if e.is_awaiting_moved_result {
        return Action::Wait(Wait::MovedResult);
    }
    if e.holder_count > 0 || e.is_executing {
        if !e.is_unmovable_grace_over {
            return Action::Wait(Wait::UnmovableGrace);
        }
        return if e.is_backgrounding_disabled { Action::Cancel } else { Action::Interrupt };
    }
    if !e.is_main_request_in_flight {
        return Action::Wait(Wait::NotSampling);
    }
    Action::Interrupt
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Turn {
    pub active: bool,
    pub running: bool,
    pub dispatching: bool,
    pub aborted: bool,
}

impl Turn {
    fn running_unstopped(self) -> bool {
        self.running && !self.aborted
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TurnEvidence {
    pub held_by_dialog: bool,
    pub tool_call_starting: bool,
    pub compacting: bool,
    pub ask_up: bool,
    pub main_request_in_flight: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenCall {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shell {
    pub tool_use_id: String,
    pub own: bool,
    pub inner: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Agent {
    pub task_id: String,
    pub tool_use_id: String,
}

pub trait Host {
    fn queue(&self) -> Vec<Queued>;
    fn turn(&self) -> Turn;
    fn fold_in_flight(&self, uuid: &str) -> bool;
    fn fold_suspended(&self) -> bool;
    fn promote_to_now(&mut self, uuid: &str) -> bool;
    fn demote_from_now(&mut self, uuid: &str, to: Priority);
    fn evidence(&self) -> TurnEvidence;
    fn open_calls(&self) -> Vec<OpenCall>;
    fn shells(&self) -> Vec<Shell>;
    fn agents(&self) -> Vec<Agent>;
    fn backgrounding_disabled(&self) -> bool;
    fn move_shells(&mut self, shells: &[Shell]) -> Vec<String>;
    fn move_agent(&mut self, agent: &Agent) -> bool;
    fn interrupt_for_submit(&mut self) -> Option<bool>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Undecided,
    DeliveredEarly,
    NothingMoved,
    FellBackToCancel,
    Waited(Wait),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    uuid: String,
    outcome: Outcome,
    raised_from: Option<Priority>,
}

#[derive(Debug, Default)]
pub struct Delivery {
    agent: Option<String>,
    entries: Vec<Entry>,
    next_round: Option<Instant>,
    following: bool,
    last_queue: Vec<String>,
    last_active: bool,
    logged: String,
    turn_ended: bool,
    grace: u32,
    window: Option<Instant>,
    fold_taken: bool,
    moved: HashSet<String>,
    moved_rounds: u32,
}

impl Delivery {
    pub fn new(agent: Option<String>) -> Delivery {
        Delivery { agent, ..Delivery::default() }
    }

    fn held(&self, uuid: &str) -> bool {
        self.entries.iter().any(|entry| entry.uuid == uuid)
    }

    fn entry_mut(&mut self, uuid: &str) -> Option<&mut Entry> {
        self.entries.iter_mut().find(|entry| entry.uuid == uuid)
    }

    pub fn is_delivering(&self) -> bool {
        !self.entries.is_empty()
    }

    pub fn held_uuids(&self) -> Vec<String> {
        self.entries.iter().map(|entry| entry.uuid.clone()).collect()
    }

    pub fn send_queued_now(&mut self, host: &mut dyn Host, now: Instant) -> bool {
        self.start(host, now, &|item| item.typed)
    }

    fn take(&mut self, queue: &[Queued], pick: &dyn Fn(&Queued) -> bool) {
        for item in queue {
            if item.mine && item.mode == Mode::Prompt && pick(item) && !self.held(&item.uuid) {
                self.entries.push(Entry { uuid: item.uuid.clone(), outcome: Outcome::Undecided, raised_from: None });
            }
        }
    }

    fn start(&mut self, host: &mut dyn Host, now: Instant, pick: &dyn Fn(&Queued) -> bool) -> bool {
        let turn = host.turn();
        if !turn.running && !turn.dispatching {
            self.reset(host);
            return false;
        }
        let queue = host.queue();
        self.take(&queue, pick);
        if self.entries.is_empty() {
            return false;
        }
        let verdict = {
            let held = |uuid: &str| self.held(uuid);
            let fold = |uuid: &str| host.fold_in_flight(uuid);
            head(&queue, &held, &fold, host.fold_suspended()).map(|of| of.head)
        };
        if matches!(verdict, Some(Head::BehindEarlier | Head::EndedByHook)) {
            self.reset(host);
            return false;
        }
        self.turn_ended = false;
        self.fold_taken = false;
        if !self.following {
            self.following = true;
            self.last_queue = queue.iter().map(|item| item.uuid.clone()).collect();
            self.last_active = turn.active;
        }
        if self.next_round.is_none() {
            self.next_round = Some(now);
            self.window = Some(now + OPENING_WINDOW);
        }
        true
    }

    fn schedule_in(&mut self, now: Instant, after: Duration) {
        self.next_round = Some(now + after);
    }

    fn stop_rounds(&mut self) {
        self.next_round = None;
        self.window = None;
        self.grace = 0;
        self.moved.clear();
        self.moved_rounds = 0;
    }

    fn reset(&mut self, host: &mut dyn Host) {
        self.stop_rounds();
        self.following = false;
        self.demote_raised(host);
        self.entries.clear();
        self.logged.clear();
        self.turn_ended = false;
        self.fold_taken = false;
    }

    fn again(&mut self, now: Instant) {
        if !self.entries.is_empty() {
            self.schedule_in(now, CHECK_EVERY);
        }
    }

    fn demote_raised(&mut self, host: &mut dyn Host) {
        for entry in &mut self.entries {
            if let Some(from) = entry.raised_from.take() {
                host.demote_from_now(&entry.uuid, from);
            }
        }
    }

    fn prune(&mut self, host: &dyn Host) {
        let queue = host.queue();
        let mut fold_taken = false;
        self.entries.retain(|entry| {
            if queue.iter().any(|item| item.uuid == entry.uuid) {
                return true;
            }
            if host.fold_in_flight(&entry.uuid) {
                fold_taken = true;
            }
            false
        });
        self.fold_taken |= fold_taken;
    }

    pub fn poll(&mut self, host: &mut dyn Host, now: Instant) {
        if self.following {
            let active = host.turn().active;
            if active != self.last_active {
                self.last_active = active;
                self.turn_changed(host, active);
            }
        }
        if self.following {
            let queue: Vec<String> = host.queue().into_iter().map(|item| item.uuid).collect();
            if queue != self.last_queue {
                self.last_queue = queue;
                self.queue_changed(host, now);
            }
        }
        if self.window.is_some_and(|end| now >= end) {
            self.window = None;
        }
        if self.next_round.is_some_and(|due| now >= due) {
            self.next_round = None;
            self.round(host, now);
        }
    }

    fn queue_changed(&mut self, host: &mut dyn Host, now: Instant) {
        let first = self.entries.first().map(|entry| entry.uuid.clone());
        self.prune(host);
        if self.entries.is_empty() {
            self.reset(host);
            return;
        }
        if self.fold_taken {
            self.stop_rounds();
            return;
        }
        let new_first = self.entries.first().map(|entry| entry.uuid.clone());
        if new_first != first && (self.next_round.is_some() || host.turn().active) {
            self.schedule_in(now, Duration::ZERO);
        }
    }

    fn turn_changed(&mut self, host: &mut dyn Host, active: bool) {
        if !active {
            self.turn_ended = true;
            self.stop_rounds();
            return;
        }
        if self.turn_ended {
            self.reset(host);
        }
    }

    fn round(&mut self, host: &mut dyn Host, now: Instant) {
        self.prune(host);
        if self.entries.is_empty() {
            self.reset(host);
            return;
        }
        let queue = host.queue();
        let turn = host.turn();
        let head_of = {
            let held = |uuid: &str| self.held(uuid);
            let fold = |uuid: &str| host.fold_in_flight(uuid);
            head(&queue, &held, &fold, host.fold_suspended())
        };
        let open_calls = host.open_calls();
        let open = open_map(&open_calls);
        let shells = holding_shells(host.shells(), &open);
        let raised = turn.active && self.entries.iter().any(|entry| entry.raised_from.is_some());
        let disabled = host.backgrounding_disabled();
        if raised && !disabled {
            host.move_shells(&shells);
        }
        let Some(head_of) = head_of.filter(|of| self.held(&of.uuid)) else {
            if raised {
                self.again(now);
            } else {
                self.stop_rounds();
            }
            return;
        };
        let agents = holding_agents(host.agents(), &open);
        let movable_shells: Vec<Shell> = if disabled { Vec::new() } else { shells.clone() };
        let movable_agents: Vec<Agent> = if disabled {
            Vec::new()
        } else {
            agents.iter().filter(|agent| movable_agent(&open, agent)).cloned().collect()
        };
        let evidence = host.evidence();
        self.moved.retain(|call| open.contains_key(call));
        let holders = shells.len() + agents.len();
        let unmovable = shells.len() - movable_shells.len() + (agents.len() - movable_agents.len());
        let opening = self.window.is_some()
            && !open.is_empty()
            && open.values().all(|name| name == SEND_USER_FILE || (name == EXIT_PLAN_MODE && !evidence.ask_up));
        let seen = Evidence {
            head: head_of.head,
            has_fold_taken_prompt: self.fold_taken,
            is_local_turn_active: turn.active,
            is_local_turn_running: turn.running_unstopped(),
            is_held_by_dialog: evidence.held_by_dialog,
            holder_count: holders,
            unmovable_holder_count: unmovable,
            is_executing: evidence.tool_call_starting || !open.is_empty(),
            is_awaiting_moved_result: !self.moved.is_empty(),
            is_backgrounding_disabled: disabled,
            is_compacting: evidence.compacting,
            is_unmovable_grace_over: self.grace >= GRACE_ROUNDS && !opening,
            is_main_request_in_flight: evidence.main_request_in_flight,
        };
        let action = decide(&seen);
        let line = format!(
            "{} head={} holders={} executing={}",
            action.as_str(),
            head_of.head.as_str(),
            seen.holder_count,
            seen.is_executing
        );
        if line != self.logged {
            crate::skills::debug_log_line(&format!("[low-latency-submit] {line} agent={}", self.agent.as_deref().unwrap_or("main")));
            self.logged = line;
        }
        match action {
            Action::StandBy => self.stop_rounds(),
            Action::Wait(reason) => {
                self.grace = if reason == Wait::UnmovableGrace { self.grace + 1 } else { 0 };
                if reason == Wait::MovedResult {
                    self.moved_rounds += 1;
                    if self.moved_rounds >= MOVED_RESULT_ROUNDS {
                        self.moved.clear();
                    }
                }
                if reason != Wait::NotReady {
                    if let Some(entry) = self.entry_mut(&head_of.uuid).filter(|entry| entry.outcome == Outcome::Undecided) {
                        entry.outcome = Outcome::Waited(reason);
                    }
                }
                self.again(now);
            }
            Action::Background => {
                let before = self.entry_mut(&head_of.uuid).map(|entry| std::mem::replace(&mut entry.outcome, Outcome::DeliveredEarly));
                let mut moved = host.move_shells(&movable_shells);
                moved.extend(movable_agents.iter().filter(|agent| host.move_agent(agent)).map(|agent| agent.tool_use_id.clone()));
                let count = moved.len();
                if !self.entries.is_empty() {
                    self.moved_rounds = 0;
                    self.moved.extend(moved);
                }
                if count == 0 {
                    if let Some(entry) = self.entry_mut(&head_of.uuid) {
                        entry.outcome = match before {
                            Some(Outcome::Undecided) | None => Outcome::NothingMoved,
                            Some(other) => other,
                        };
                    }
                    if seen.is_unmovable_grace_over {
                        if disabled {
                            self.cancel(host, &head_of.uuid);
                        } else {
                            self.raise(host, now, &head_of.uuid, head_of.priority);
                        }
                        return;
                    }
                    if !self.entries.is_empty() {
                        self.grace += 1;
                    }
                } else {
                    self.grace = 0;
                }
                self.again(now);
            }
            Action::Interrupt => self.raise(host, now, &head_of.uuid, head_of.priority),
            Action::Cancel => self.cancel(host, &head_of.uuid),
        }
    }

    fn cancel(&mut self, host: &mut dyn Host, uuid: &str) {
        match host.interrupt_for_submit() {
            None => {
                if let Some(entry) = self.entry_mut(uuid).filter(|entry| entry.outcome == Outcome::Undecided) {
                    entry.outcome = Outcome::NothingMoved;
                }
            }
            Some(_) => {
                if let Some(entry) = self.entry_mut(uuid).filter(|entry| entry.outcome != Outcome::DeliveredEarly) {
                    entry.outcome = Outcome::FellBackToCancel;
                }
            }
        }
        self.stop_rounds();
    }

    fn raise(&mut self, host: &mut dyn Host, now: Instant, uuid: &str, from: Priority) {
        self.grace = 0;
        let promoted = host.promote_to_now(uuid);
        if let Some(entry) = self.entry_mut(uuid) {
            if promoted {
                entry.raised_from = Some(from);
                entry.outcome = Outcome::DeliveredEarly;
            } else {
                entry.raised_from = None;
            }
        }
        self.again(now);
    }

    #[cfg(test)]
    fn outcome(&self, uuid: &str) -> Option<Outcome> {
        self.entries.iter().find(|entry| entry.uuid == uuid).map(|entry| entry.outcome)
    }
}

fn open_map(calls: &[OpenCall]) -> HashMap<String, String> {
    calls.iter().map(|call| (call.id.clone(), call.name.clone())).collect()
}

fn holding_shells(shells: Vec<Shell>, open: &HashMap<String, String>) -> Vec<Shell> {
    shells
        .into_iter()
        .filter(|shell| (shell.inner && shell.tool_use_id.contains(PREAMBLE)) || shell.own)
        .filter(|shell| open.contains_key(owning_call(&shell.tool_use_id)))
        .collect()
}

fn holding_agents(agents: Vec<Agent>, open: &HashMap<String, String>) -> Vec<Agent> {
    agents.into_iter().filter(|agent| open.contains_key(&agent.tool_use_id)).collect()
}

fn movable_agent(open: &HashMap<String, String>, agent: &Agent) -> bool {
    matches!(open.get(&agent.tool_use_id).map(String::as_str), Some("Agent" | "Task" | "Skill"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn evidence() -> Evidence {
        Evidence {
            head: Head::Deliverable,
            has_fold_taken_prompt: false,
            is_local_turn_active: true,
            is_local_turn_running: true,
            is_held_by_dialog: false,
            holder_count: 0,
            unmovable_holder_count: 0,
            is_executing: false,
            is_awaiting_moved_result: false,
            is_backgrounding_disabled: false,
            is_compacting: false,
            is_unmovable_grace_over: false,
            is_main_request_in_flight: true,
        }
    }

    #[test]
    fn the_decision_follows_the_reference_order() {
        assert_eq!(decide(&Evidence { is_local_turn_active: false, ..evidence() }), Action::StandBy);
        assert_eq!(decide(&Evidence { head: Head::EndedByHook, ..evidence() }), Action::StandBy);
        assert_eq!(decide(&Evidence { has_fold_taken_prompt: true, is_held_by_dialog: true, ..evidence() }), Action::StandBy);
        assert_eq!(decide(&Evidence { is_held_by_dialog: true, holder_count: 1, ..evidence() }), Action::Wait(Wait::HeldByDialog));
        assert_eq!(decide(&Evidence { is_local_turn_running: false, ..evidence() }), Action::Wait(Wait::NotReady));
        assert_eq!(decide(&Evidence { head: Head::BehindEarlier, holder_count: 1, ..evidence() }), Action::Wait(Wait::BehindEarlier));
        assert_eq!(decide(&Evidence { holder_count: 2, unmovable_holder_count: 1, is_compacting: true, is_awaiting_moved_result: true, ..evidence() }), Action::Background);
        assert_eq!(decide(&Evidence { is_compacting: true, ..evidence() }), Action::Wait(Wait::Compacting));
        assert_eq!(decide(&Evidence { is_awaiting_moved_result: true, ..evidence() }), Action::Wait(Wait::MovedResult));
        let stuck = Evidence { holder_count: 1, unmovable_holder_count: 1, ..evidence() };
        assert_eq!(decide(&stuck), Action::Wait(Wait::UnmovableGrace));
        assert_eq!(decide(&Evidence { is_unmovable_grace_over: true, ..stuck.clone() }), Action::Interrupt);
        assert_eq!(decide(&Evidence { is_unmovable_grace_over: true, is_backgrounding_disabled: true, ..stuck }), Action::Cancel);
        assert_eq!(decide(&Evidence { is_executing: true, ..evidence() }), Action::Wait(Wait::UnmovableGrace));
        assert_eq!(decide(&Evidence { is_main_request_in_flight: false, ..evidence() }), Action::Wait(Wait::NotSampling));
        assert_eq!(decide(&evidence()), Action::Interrupt);
    }

    fn queued(uuid: &str) -> Queued {
        Queued { uuid: uuid.into(), mine: true, priority: Priority::Next, mode: Mode::Prompt, typed: true, ended_by_hook: false, screening: false, waits_out: false }
    }

    #[test]
    fn the_head_is_the_first_held_prompt_not_yet_raised() {
        let held = |uuid: &str| uuid != "x";
        let none = |_: &str| false;
        let queue = vec![queued("a"), queued("b")];
        assert_eq!(head(&queue, &held, &none, false).unwrap(), HeadOf { head: Head::Deliverable, uuid: "a".into(), priority: Priority::Next });
        let raised = vec![Queued { priority: Priority::Now, ..queued("a") }, queued("b")];
        assert_eq!(head(&raised, &held, &none, false).unwrap().head, Head::NotReady, "a raised prompt of this agent is ahead");
        let earlier = vec![Queued { mode: Mode::Bash, ..queued("x") }, queued("b")];
        assert_eq!(head(&earlier, &held, &none, false).unwrap().head, Head::BehindEarlier);
        let waiting = vec![Queued { waits_out: true, ..queued("x") }, queued("b")];
        assert_eq!(head(&waiting, &held, &none, false).unwrap().head, Head::Deliverable);
        let later = vec![Queued { priority: Priority::Later, ..queued("a") }];
        assert_eq!(head(&later, &held, &none, false).unwrap().priority, Priority::Later);
        assert_eq!(head(&queue, &held, &|uuid: &str| uuid == "a", false).unwrap().head, Head::NotReady);
        assert_eq!(head(&queue, &held, &none, true).unwrap().head, Head::NotReady);
        assert_eq!(head(&[Queued { ended_by_hook: true, ..queued("a") }], &held, &none, true).unwrap().head, Head::EndedByHook);
        assert!(head(&[queued("x")], &held, &none, false).is_none());
    }

    #[test]
    fn a_skill_shell_holds_through_its_skill_call() {
        assert_eq!(owning_call("toolu_1:preamble-0"), "toolu_1");
        assert_eq!(owning_call("toolu_1"), "toolu_1");
        let open = open_map(&[OpenCall { id: "toolu_1".into(), name: "Skill".into() }]);
        let shell = |id: &str, own: bool, inner: bool| Shell { tool_use_id: id.into(), own, inner };
        let held = holding_shells(vec![shell("toolu_1:preamble-0", false, true), shell("toolu_2", true, false), shell("toolu_1", false, false)], &open);
        assert_eq!(held, vec![shell("toolu_1:preamble-0", false, true)]);
    }

    #[derive(Default)]
    struct Fake {
        queue: Vec<Queued>,
        turn: Turn,
        evidence: TurnEvidence,
        open: Vec<OpenCall>,
        shells: Vec<Shell>,
        agents: Vec<Agent>,
        disabled: bool,
        moved_shells: Vec<String>,
        moved_agents: Vec<String>,
        raised: Vec<String>,
        demoted: Vec<String>,
        cut: usize,
        folded: Vec<String>,
    }

    impl Host for Fake {
        fn queue(&self) -> Vec<Queued> { self.queue.clone() }
        fn turn(&self) -> Turn { self.turn }
        fn fold_in_flight(&self, uuid: &str) -> bool { self.folded.iter().any(|folded| folded == uuid) }
        fn fold_suspended(&self) -> bool { false }
        fn promote_to_now(&mut self, uuid: &str) -> bool {
            let Some(item) = self.queue.iter_mut().find(|item| item.uuid == uuid && item.priority != Priority::Now) else { return false };
            item.priority = Priority::Now;
            self.raised.push(uuid.into());
            true
        }
        fn demote_from_now(&mut self, uuid: &str, to: Priority) {
            if let Some(item) = self.queue.iter_mut().find(|item| item.uuid == uuid) {
                item.priority = to;
            }
            self.demoted.push(uuid.into());
        }
        fn evidence(&self) -> TurnEvidence { self.evidence }
        fn open_calls(&self) -> Vec<OpenCall> { self.open.clone() }
        fn shells(&self) -> Vec<Shell> { self.shells.clone() }
        fn agents(&self) -> Vec<Agent> { self.agents.clone() }
        fn backgrounding_disabled(&self) -> bool { self.disabled }
        fn move_shells(&mut self, shells: &[Shell]) -> Vec<String> {
            let moved: Vec<String> = shells.iter().map(|shell| owning_call(&shell.tool_use_id).to_string()).collect();
            self.moved_shells.extend(shells.iter().map(|shell| shell.tool_use_id.clone()));
            self.shells.retain(|shell| !shells.contains(shell));
            moved
        }
        fn move_agent(&mut self, agent: &Agent) -> bool {
            self.moved_agents.push(agent.task_id.clone());
            self.agents.retain(|held| held != agent);
            true
        }
        fn interrupt_for_submit(&mut self) -> Option<bool> {
            self.cut += 1;
            Some(true)
        }
    }

    fn running() -> Fake {
        Fake { queue: vec![queued("p")], turn: Turn { active: true, running: true, dispatching: false, aborted: false }, ..Fake::default() }
    }

    fn rounds(delivery: &mut Delivery, host: &mut Fake, start: Instant, count: u32) -> Instant {
        let mut at = start;
        for _ in 0..count {
            at += CHECK_EVERY;
            delivery.poll(host, at);
        }
        at
    }

    #[test]
    fn a_running_command_moves_and_the_turn_goes_on() {
        let mut host = running();
        host.open = vec![OpenCall { id: "toolu_b".into(), name: "Bash".into() }];
        host.shells = vec![Shell { tool_use_id: "toolu_b".into(), own: true, inner: false }];
        let start = Instant::now();
        let mut delivery = Delivery::new(None);
        assert!(delivery.send_queued_now(&mut host, start));
        delivery.poll(&mut host, start);
        assert_eq!(host.moved_shells, vec!["toolu_b".to_string()]);
        assert!(host.raised.is_empty() && host.cut == 0, "the turn was not stopped");
        assert_eq!(delivery.outcome("p"), Some(Outcome::DeliveredEarly));
        rounds(&mut delivery, &mut host, start, 1);
        assert!(host.raised.is_empty());
        host.open.clear();
        host.folded.push("p".into());
        host.queue.clear();
        rounds(&mut delivery, &mut host, start + CHECK_EVERY, 1);
        assert!(!delivery.is_delivering());
        assert!(host.raised.is_empty() && host.cut == 0);
    }

    #[test]
    fn a_skill_s_inline_shell_moves() {
        let mut host = running();
        host.open = vec![OpenCall { id: "toolu_s".into(), name: "Skill".into() }];
        host.shells = vec![Shell { tool_use_id: "toolu_s:preamble-0".into(), own: false, inner: true }];
        let start = Instant::now();
        let mut delivery = Delivery::new(None);
        assert!(delivery.send_queued_now(&mut host, start));
        delivery.poll(&mut host, start);
        assert_eq!(host.moved_shells, vec!["toolu_s:preamble-0".to_string()]);
        assert!(host.raised.is_empty() && host.cut == 0);
    }

    #[test]
    fn an_unmovable_call_is_interrupted_after_its_grace() {
        let mut host = running();
        host.open = vec![OpenCall { id: "toolu_r".into(), name: "Read".into() }];
        let start = Instant::now();
        let mut delivery = Delivery::new(None);
        delivery.send_queued_now(&mut host, start);
        delivery.poll(&mut host, start);
        assert!(host.raised.is_empty());
        let at = rounds(&mut delivery, &mut host, start, 1);
        assert!(host.raised.is_empty(), "the second round still waits");
        rounds(&mut delivery, &mut host, at, 1);
        assert_eq!(host.raised, vec!["p".to_string()]);
        assert_eq!(delivery.outcome("p"), Some(Outcome::DeliveredEarly));
    }

    #[test]
    fn a_file_send_keeps_the_grace_while_the_window_is_open() {
        let mut host = running();
        host.open = vec![OpenCall { id: "toolu_f".into(), name: SEND_USER_FILE.into() }];
        let start = Instant::now();
        let mut delivery = Delivery::new(None);
        delivery.send_queued_now(&mut host, start);
        delivery.poll(&mut host, start);
        let at = rounds(&mut delivery, &mut host, start, 10);
        assert!(host.raised.is_empty());
        rounds(&mut delivery, &mut host, at.max(start + OPENING_WINDOW), 2);
        assert_eq!(host.raised, vec!["p".to_string()]);
    }

    #[test]
    fn a_streaming_answer_is_interrupted_and_a_session_without_background_cuts() {
        let mut host = running();
        host.evidence.main_request_in_flight = true;
        let start = Instant::now();
        let mut delivery = Delivery::new(None);
        delivery.send_queued_now(&mut host, start);
        delivery.poll(&mut host, start);
        assert_eq!(host.raised, vec!["p".to_string()]);

        let mut host = running();
        host.disabled = true;
        host.open = vec![OpenCall { id: "toolu_b".into(), name: "Bash".into() }];
        host.shells = vec![Shell { tool_use_id: "toolu_b".into(), own: true, inner: false }];
        let mut delivery = Delivery::new(None);
        delivery.send_queued_now(&mut host, start);
        delivery.poll(&mut host, start);
        rounds(&mut delivery, &mut host, start, 2);
        assert!(host.moved_shells.is_empty());
        assert_eq!(host.cut, 1);
        assert_eq!(delivery.outcome("p"), Some(Outcome::FellBackToCancel));
    }

    #[test]
    fn only_an_agent_call_s_agent_moves() {
        let mut host = running();
        host.open = vec![OpenCall { id: "toolu_a".into(), name: "Agent".into() }, OpenCall { id: "toolu_m".into(), name: "mcp__x__y".into() }];
        host.agents = vec![
            Agent { task_id: "a1".into(), tool_use_id: "toolu_a".into() },
            Agent { task_id: "a2".into(), tool_use_id: "toolu_m".into() },
        ];
        let start = Instant::now();
        let mut delivery = Delivery::new(None);
        delivery.send_queued_now(&mut host, start);
        delivery.poll(&mut host, start);
        assert_eq!(host.moved_agents, vec!["a1".to_string()]);
    }

    #[test]
    fn a_press_without_a_turn_or_behind_an_earlier_line_declines() {
        let start = Instant::now();
        let mut idle = Fake { queue: vec![queued("p")], ..Fake::default() };
        assert!(!Delivery::new(None).send_queued_now(&mut idle, start));
        let mut host = running();
        host.queue.insert(0, Queued { mode: Mode::Bash, typed: false, ..queued("x") });
        assert!(!Delivery::new(None).send_queued_now(&mut host, start));

        let mut host = running();
        host.evidence.main_request_in_flight = true;
        let mut delivery = Delivery::new(None);
        delivery.send_queued_now(&mut host, start);
        delivery.poll(&mut host, start);
        assert_eq!(host.raised, vec!["p".to_string()]);
        host.turn.active = false;
        delivery.poll(&mut host, start + CHECK_EVERY);
        assert!(host.demoted.is_empty(), "the prompt stays raised while it waits for its turn");
        host.turn.active = true;
        delivery.poll(&mut host, start + CHECK_EVERY * 2);
        assert_eq!(host.demoted, vec!["p".to_string()]);
        assert!(!delivery.is_delivering());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_skill_shell_a_press_moves_answers_with_the_move() {
        let dir = std::env::temp_dir().join(format!("skill-shell-move-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let rt = std::sync::Arc::new(crate::tools::Runtime::for_test_session(&dir));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let call_id = format!("toolu_skill_{}", uuid::Uuid::new_v4().simple());
        let shell = format!("{call_id}{PREAMBLE}0");
        let mover = tokio::spawn(async move {
            for _ in 0..100 {
                if crate::tools::bash::foreground_commands_of(None).contains(&shell) {
                    return crate::tools::bash::move_command_for_message(&shell);
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            false
        });
        let call = crate::skills::ShellCall { rt, tool_use_id: call_id, tx };
        let cwd = dir.clone();
        let expanded = tokio::spawn(async move { crate::skills::expand_shell_in_call("before !`sleep 6; echo late` after", &cwd, &call, "test") }).await.unwrap().unwrap();
        assert!(mover.await.unwrap(), "the shell became a command a press can move");
        assert!(expanded.starts_with("before Command was moved to the background (ID: "), "{expanded}");
        assert!(expanded.contains("so that a message that arrived while it was running can reach you; it was not interrupted."), "{expanded}");
        assert!(expanded.ends_with(" after"), "{expanded}");
        assert!(!expanded.contains("late"));
    }

    #[test]
    fn a_send_now_cut_stamps_the_turn_s_interruption_rows() {
        let dir = std::env::temp_dir().join(format!("send-now-stamp-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut session = crate::session::Session::create(&dir, "claude-sonnet-4-6", None, None).unwrap();
        let result = |id: &str, error: bool, text: &str| {
            vec![serde_json::json!({"type": "tool_result", "tool_use_id": id, "is_error": error, "content": text})]
        };
        mark_cut();
        session.record_tool_results(result("toolu_cut", true, "[Request interrupted by user for tool use]"), None, None, None, false, None);
        session.record_tool_results(result("toolu_done", false, "done"), None, None, None, false, None);
        session.record_interrupted_user(None, serde_json::json!("[Request interrupted by user]")).unwrap();
        assert!(take_cut());
        session.record_interrupted_user(None, serde_json::json!("[Request interrupted by user]")).unwrap();
        let stamps: Vec<Option<bool>> = std::fs::read_to_string(&session.path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|row| row["type"] == "user")
            .map(|row| row.get("interruptedBySendNow").and_then(serde_json::Value::as_bool))
            .collect();
        assert_eq!(stamps, [Some(true), None, Some(true), None]);
        let _ = std::fs::remove_file(&session.path);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
