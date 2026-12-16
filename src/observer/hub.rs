use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};

use serde_json::{json, Value};
use tokio::sync::mpsc::UnboundedSender;

use super::digest::{self, Activity, Segment};
use crate::agent::{AgentEvent, ObserverAdmission, ObserverAdmissionResult};
use crate::agents::AgentDef;
use crate::tools::Runtime;

pub const MAIN: &str = "main";
pub const MAX_PAIRINGS: usize = 4;
pub const FANOUT_DEPTH: usize = 2;
const MAX_NAME: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Armed,
    Denied,
    Stopped,
    Retired,
}

#[derive(Debug)]
pub enum RunEnd {
    Completed,
    Failed(String),
    Stopped,
}

#[derive(Clone, Debug)]
pub struct Inherited {
    pub report_target_task: Option<String>,
    pub report_target_name: String,
    pub coordinator_task: Option<String>,
}

#[derive(Clone)]
pub struct Config {
    pub definition: AgentDef,
    pub message: Option<String>,
    pub fanout_to_subagents: bool,
    pub fanout_depth: usize,
    pub inherited: Option<Inherited>,
}

pub struct Inner {
    pub state: State,
    pub stopped_by_user: bool,
    pub observer_task_id: String,
    pub first_run_done: bool,
    pub delivering: bool,
    pub buffer: Vec<Segment>,
    pub opens_turn_unsent: bool,
    pub last_trigger: Option<String>,
}

pub struct Pairing {
    pub observer_type: String,
    pub definition: AgentDef,
    pub observed_name: String,
    pub observed_task_id: Option<String>,
    pub report_target_task: Option<String>,
    pub report_target_name: String,
    pub via_worker: Option<String>,
    pub coordinator_task: Option<String>,
    pub fanout_to_subagents: bool,
    pub fanout_depth: usize,
    pub message: Option<String>,
    pub arming_mode: String,
    pub admission: Option<ObserverAdmission>,
    pub reports: Mutex<HashSet<String>>,
    pub inner: Mutex<Inner>,
}

impl Pairing {
    pub fn state(&self) -> State {
        lock(&self.inner).state
    }
    pub fn observer_task_id(&self) -> String {
        lock(&self.inner).observer_task_id.clone()
    }
    pub fn observe_tool_results(&self) -> bool {
        self.definition.observe_tool_results != Some(false)
    }
    pub fn is_report(&self, text: &str) -> bool {
        lock(&self.reports).iter().any(|framed| text.contains(framed.as_str()))
    }
    pub fn framing(&self) -> String {
        let results = self.observe_tool_results();
        match &self.via_worker {
            None => digest::framing(&self.observed_name, self.report_target_task.as_deref().unwrap_or(MAIN), results),
            Some(worker) => {
                let nonce = digest::new_nonce();
                digest::fanout_framing(worker, &self.report_target_name, results, self.coordinator_task.as_deref().map(|task| (nonce.as_str(), task)))
            }
        }
    }
    pub fn digest_options(&self) -> digest::DigestOptions {
        digest::DigestOptions {
            observed_name: self.observed_name.clone(),
            observe_tool_results: self.observe_tool_results(),
            observer_message: self.message.clone(),
            keen_umbrella: crate::config::observer_origin_directions_enabled(),
        }
    }
}

pub struct AgentLink {
    pub rt: Weak<Runtime>,
    pub running: bool,
}

#[derive(Clone)]
pub struct ObserverTask {
    pub observer_type: String,
    pub mode: String,
    pub first_run: bool,
    pub spawn_depth: usize,
    pub first_digest: Option<digest::Delivery>,
}

struct MainLink {
    rt: Weak<Runtime>,
    tx: UnboundedSender<AgentEvent>,
}

#[derive(Default)]
struct HubState {
    pairings: HashMap<String, Vec<Arc<Pairing>>>,
    agents: HashMap<String, AgentLink>,
    observer_tasks: HashMap<String, ObserverTask>,
    waiters: HashMap<String, tokio::sync::oneshot::Sender<RunEnd>>,
    main_slot_blocked: bool,
    main_ensure_in_flight: bool,
    main_pointers: HashMap<String, String>,
    main_blocked_types: HashSet<String>,
    main_at_gate: Vec<String>,
}

pub struct Hub {
    state: Mutex<HubState>,
    main: Mutex<Option<MainLink>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

pub fn envelope_name(name: &str) -> String {
    let replaced: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '-' }).collect();
    if replaced.is_empty() { "agent".into() } else { replaced }
}

pub fn declared_names(declaration: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    declaration.split(',').map(str::trim)
        .filter(|name| !name.is_empty() && name.encode_utf16().count() <= MAX_NAME && seen.insert(*name))
        .take(MAX_PAIRINGS).map(str::to_owned).collect()
}

pub fn new_observer_id() -> String {
    let bytes = *uuid::Uuid::new_v4().as_bytes();
    let mut id = String::from("a");
    for byte in &bytes[..8] {
        id.push_str(&format!("{byte:02x}"));
    }
    id
}

impl Hub {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { state: Mutex::new(HubState::default()), main: Mutex::new(None) })
    }

    pub fn bind_main(&self, rt: &Arc<Runtime>, tx: &UnboundedSender<AgentEvent>) {
        *lock(&self.main) = Some(MainLink { rt: Arc::downgrade(rt), tx: tx.clone() });
    }

    pub fn main_link(&self) -> Option<(Arc<Runtime>, UnboundedSender<AgentEvent>)> {
        let guard = lock(&self.main);
        let link = guard.as_ref()?;
        Some((link.rt.upgrade()?, link.tx.clone()))
    }

    pub fn is_bound(&self) -> bool {
        lock(&self.main).is_some()
    }

    pub fn pairings_for(&self, key: &str) -> Vec<Arc<Pairing>> {
        lock(&self.state).pairings.get(key).cloned().unwrap_or_default()
    }

    pub fn armed_for(&self, key: &str) -> Vec<Arc<Pairing>> {
        self.pairings_for(key).into_iter().filter(|pairing| pairing.state() == State::Armed).collect()
    }

    pub fn all_pairings(&self) -> Vec<Arc<Pairing>> {
        lock(&self.state).pairings.values().flatten().cloned().collect()
    }

    pub fn is_observer_pairing(&self, task_id: &str) -> bool {
        self.all_pairings().iter().any(|pairing| pairing.observer_task_id() == task_id)
    }

    pub fn armed_by_observer(&self, task_id: &str) -> Option<Arc<Pairing>> {
        self.all_pairings().into_iter().find(|pairing| {
            let inner = lock(&pairing.inner);
            inner.observer_task_id == task_id && inner.state == State::Armed
        })
    }

    pub fn observer_task(&self, task_id: &str) -> Option<ObserverTask> {
        lock(&self.state).observer_tasks.get(task_id).cloned()
    }

    pub fn register_observer_task(&self, task_id: &str, task: ObserverTask) {
        lock(&self.state).observer_tasks.insert(task_id.to_owned(), task);
    }

    pub fn observer_depth(&self, task_id: &str) -> Option<usize> {
        lock(&self.state).observer_tasks.get(task_id).map(|task| task.spawn_depth)
    }

    pub fn mark_first_run_over(&self, task_id: &str) {
        if let Some(task) = lock(&self.state).observer_tasks.get_mut(task_id) {
            task.first_run = false;
            task.first_digest = None;
        }
    }

    pub fn is_observer_agent(&self, task_id: Option<&str>) -> bool {
        task_id.is_some_and(|id| lock(&self.state).observer_tasks.contains_key(id))
    }

    pub fn expect_end(&self, task_id: &str) -> tokio::sync::oneshot::Receiver<RunEnd> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        lock(&self.state).waiters.insert(task_id.to_owned(), tx);
        rx
    }

    pub fn run_ended(&self, task_id: &str, end: RunEnd) {
        if let Some(waiter) = lock(&self.state).waiters.remove(task_id) {
            let _ = waiter.send(end);
        }
    }

    pub fn link_agent(&self, task_id: &str, rt: &Arc<Runtime>) {
        lock(&self.state).agents.insert(task_id.to_owned(), AgentLink { rt: Arc::downgrade(rt), running: true });
    }

    pub fn set_agent_running(&self, task_id: &str, running: bool) {
        if let Some(link) = lock(&self.state).agents.get_mut(task_id) {
            link.running = running;
        }
    }

    pub fn agent_link(&self, task_id: &str) -> Option<(Arc<Runtime>, bool)> {
        let state = lock(&self.state);
        let link = state.agents.get(task_id)?;
        Some((link.rt.upgrade()?, link.running))
    }

    pub fn busy(&self) -> bool {
        self.all_pairings().iter().any(|pairing| {
            let inner = lock(&pairing.inner);
            inner.state == State::Armed && inner.delivering
        })
    }

    fn install(&self, key: &str, pairing: Arc<Pairing>) {
        let mut state = lock(&self.state);
        let list = state.pairings.entry(key.to_owned()).or_default();
        list.retain(|existing| existing.observer_type != pairing.observer_type);
        list.push(pairing);
    }

    pub fn retire_for_new_conversation(&self) {
        let mut state = lock(&self.state);
        let keys: Vec<String> = state.pairings.keys().cloned().collect();
        for key in keys {
            let mut kept = Vec::new();
            for pairing in state.pairings.get(&key).cloned().unwrap_or_default() {
                if key != MAIN && pairing.report_target_task.is_some() {
                    kept.push(pairing);
                } else {
                    let mut inner = lock(&pairing.inner);
                    if inner.state == State::Armed {
                        inner.state = State::Retired;
                    }
                }
            }
            if kept.is_empty() {
                state.pairings.remove(&key);
            } else {
                state.pairings.insert(key, kept);
            }
        }
        state.main_slot_blocked = false;
        state.main_ensure_in_flight = false;
        state.main_pointers.clear();
        state.main_blocked_types.clear();
        state.main_at_gate.clear();
    }

    pub fn enqueue(&self, key: &str, activity: Vec<Activity>, trigger: Option<String>, trigger_relay: bool, opens_turn: bool, opened_with: &[Arc<Pairing>]) {
        if activity.is_empty() && trigger.is_none() {
            return;
        }
        for pairing in self.pairings_for(key) {
            let queued = {
                let mut inner = lock(&pairing.inner);
                if inner.state != State::Armed {
                    continue;
                }
                if let Some(trigger) = &trigger {
                    inner.last_trigger = Some(trigger.clone());
                }
                if !opened_with.iter().any(|opened| Arc::ptr_eq(opened, &pairing)) {
                    continue;
                }
                let kept: Vec<Activity> = if pairing.observe_tool_results() {
                    activity.clone()
                } else {
                    activity.iter().filter(|item| !matches!(item, Activity::ToolResult { .. } | Activity::GuidanceLoaded { .. } | Activity::SkillsDiscovered { .. })).cloned().collect()
                };
                let opens = opens_turn || inner.opens_turn_unsent;
                inner.opens_turn_unsent = kept.is_empty() && trigger.is_none() && opens;
                if kept.is_empty() && trigger.is_none() {
                    continue;
                }
                let mut items = vec![Activity::SegmentContext { opens_turn: opens, trigger: trigger.clone(), trigger_relay }];
                items.extend(kept);
                inner.buffer.push(Segment(items));
                true
            };
            if queued {
                super::deliver::schedule(self, &pairing);
            }
        }
    }

    pub fn inherit(&self, parent: &Arc<Pairing>, spawned: &AgentDef, spawned_is_observer: bool) -> Option<Config> {
        if parent.state() != State::Armed {
            return None;
        }
        if spawned_is_observer || spawned.agent_type == parent.observer_type {
            crate::skills::debug_log_line(&format!("[agentObserver] not fanning out to observer agent '{}' (no chaining)", spawned.agent_type));
            return None;
        }
        if !parent.fanout_to_subagents {
            return None;
        }
        if parent.fanout_depth >= FANOUT_DEPTH {
            crate::skills::debug_log_line(&format!("[agentObserver] fan-out depth cap reached for '{}' — unobserved", spawned.agent_type));
            return None;
        }
        if !crate::config::observer_subagent_fanout_enabled() {
            return None;
        }
        let coordinator_task = parent.coordinator_task.clone().or_else(|| {
            if parent.via_worker.is_none() { lock(&parent.inner).last_trigger.clone() } else { None }
        });
        Some(Config {
            definition: parent.definition.clone(),
            message: parent.message.clone(),
            fanout_to_subagents: spawned.observe_subagents != Some(false),
            fanout_depth: parent.fanout_depth + 1,
            inherited: Some(Inherited {
                report_target_task: parent.report_target_task.clone(),
                report_target_name: parent.report_target_name.clone(),
                coordinator_task,
            }),
        })
    }

    pub fn declared_configs(observed: &AgentDef, active: &[AgentDef], observed_is_observer: bool) -> Vec<Config> {
        if observed_is_observer && observed.observer.is_some() {
            crate::skills::debug_log_line(&format!("[agentObserver] ignoring observer declaration on observer agent '{}' (no chaining)", observed.agent_type));
        }
        crate::agents::observer_declarations(observed, active, observed_is_observer).into_iter().map(|declaration| Config {
            definition: declaration.definition.clone(),
            message: declaration.message.map(str::to_owned),
            fanout_to_subagents: declaration.fanout_to_subagents,
            fanout_depth: declaration.fanout_depth,
            inherited: None,
        }).collect()
    }

    #[allow(clippy::too_many_arguments)]
    async fn arm(
        &self,
        rt: &Arc<Runtime>,
        key: &str,
        observed_task_id: Option<&str>,
        observed_name: &str,
        observed_agent_type: Option<&str>,
        config: Config,
        admission: Option<ObserverAdmission>,
        persisted_mode: Option<String>,
        reattach: Option<String>,
        inherited_from: Option<(&str, &Arc<Pairing>)>,
    ) {
        if !self.is_bound() {
            return;
        }
        let inherits = config.inherited.is_some();
        let kind = config.definition.agent_type.clone();
        let still_valid = |hub: &Hub| match (inherits, inherited_from) {
            (true, Some((parent_key, parent))) => hub
                .pairings_for(parent_key)
                .iter()
                .find(|existing| existing.observer_type == kind)
                .is_some_and(|existing| existing.state() == State::Armed && Arc::ptr_eq(existing, parent)),
            _ => true,
        };
        if !still_valid(self) {
            return;
        }
        let observer_type = config.definition.agent_type.clone();
        let envelope = envelope_name(observed_name);
        let is_main = key == MAIN;
        let current_mode = rt.policy.lock().unwrap_or_else(|error| error.into_inner()).mode.as_str().to_owned();
        let arming_mode = persisted_mode.unwrap_or(current_mode);
        let allowed_types: Option<Vec<String>> = None;
        let admission = match admission {
            Some(admission) => Some(admission),
            None => ObserverAdmission::capture(rt, &observer_type, &envelope, allowed_types.as_deref()),
        };
        let observer_task_id = reattach.clone().unwrap_or_else(new_observer_id);
        let inherited = config.inherited.clone();
        let pairing = Arc::new(Pairing {
            observer_type: observer_type.clone(),
            definition: config.definition,
            observed_name: envelope.clone(),
            observed_task_id: observed_task_id.map(str::to_owned),
            report_target_task: match &inherited {
                Some(inherited) => inherited.report_target_task.clone(),
                None => observed_task_id.map(str::to_owned),
            },
            report_target_name: match &inherited {
                Some(inherited) => inherited.report_target_name.clone(),
                None => envelope.clone(),
            },
            via_worker: inherited.as_ref().map(|_| envelope.clone()),
            coordinator_task: inherited.as_ref().and_then(|inherited| inherited.coordinator_task.clone()),
            fanout_to_subagents: config.fanout_to_subagents,
            fanout_depth: config.fanout_depth,
            message: config.message,
            arming_mode: arming_mode.clone(),
            admission,
            reports: Mutex::new(HashSet::new()),
            inner: Mutex::new(Inner {
                state: State::Armed,
                stopped_by_user: false,
                observer_task_id: observer_task_id.clone(),
                first_run_done: reattach.is_some(),
                delivering: false,
                buffer: Vec::new(),
                opens_turn_unsent: false,
                last_trigger: None,
            }),
        });
        if is_main {
            lock(&self.state).main_at_gate.push(observer_type.clone());
        }
        let verdict = match &pairing.admission {
            Some(admission) => admission.check(rt, &observer_task_id).await,
            None => ObserverAdmissionResult::Deny,
        };
        if is_main {
            let mut state = lock(&self.state);
            if let Some(at) = state.main_at_gate.iter().position(|kind| *kind == observer_type) {
                state.main_at_gate.remove(at);
            }
        }
        if verdict == ObserverAdmissionResult::Deny {
            crate::skills::debug_log_line(&format!("[agentObserver] arm-time permission denied for observer '{observer_type}' on '{observed_name}'"));
            if is_main {
                lock(&pairing.inner).state = State::Denied;
                self.install(key, pairing);
            }
            return;
        }
        if !still_valid(self) || (is_main && lock(&self.state).main_slot_blocked) {
            return;
        }
        self.install(key, pairing.clone());
        if is_main {
            let any_stopped = self.pairings_for(key).iter().any(|existing| lock(&existing.inner).stopped_by_user);
            lock(&self.state).main_pointers.insert(observer_type.clone(), observer_task_id.clone());
            if any_stopped {
                self.write_main_pointer(rt, &pairing.observer_type, &observer_task_id);
            }
        }
        if let Some(task_id) = observed_task_id {
            let mut patch = json!({
                "observerTaskId": observer_task_id,
                "observerTaskIds": { observer_type.clone(): observer_task_id },
                "armingPermissionMode": arming_mode,
            });
            if let Some(agent_type) = observed_agent_type {
                patch["agentType"] = json!(agent_type);
            }
            crate::tools::task::merge_agent_sidecar(rt, task_id, &patch);
        }
    }

    pub async fn ensure_main(rt: &Arc<Runtime>) {
        let Some(definition) = crate::main_agent::current() else { return };
        let Some(declaration) = definition.observer.as_deref() else { return };
        let hub = rt.observers.clone();
        {
            let state = lock(&hub.state);
            if state.main_slot_blocked || state.main_ensure_in_flight {
                return;
            }
        }
        let declared = declared_names(declaration);
        let paired = hub.pairings_for(MAIN);
        let (settled, pointers) = {
            let state = lock(&hub.state);
            (settled_types(&declared, &paired, &state.main_blocked_types, &state.main_pointers), state.main_pointers.clone())
        };
        if declared.iter().all(|name| settled.contains(name)) {
            return;
        }
        let capacity = MAX_PAIRINGS.saturating_sub(paired.iter().filter(|pairing| pairing.state() == State::Armed).count());
        let active = crate::agents::discover(&rt.cwd());
        let configs: Vec<Config> = Hub::declared_configs(&definition, &active, false).into_iter()
            .filter(|config| !settled.contains(&config.definition.agent_type)).collect();
        if (configs.is_empty() || capacity == 0) && !(!paired.is_empty() && declared.iter().any(|name| !settled.contains(name) && !pointers.contains_key(name))) {
            return;
        }
        lock(&hub.state).main_ensure_in_flight = true;
        let record = read_main_record(rt);
        let mut known: HashMap<String, String> = record.ids.clone();
        for (kind, id) in &pointers {
            known.insert(kind.clone(), id.clone());
        }
        let mut to_arm: Vec<(Config, Option<String>)> = Vec::new();
        for config in configs {
            let kind = config.definition.agent_type.clone();
            let prior = record.ids.get(&kind).cloned().or_else(|| record.untyped.clone());
            let typed = record.ids.contains_key(&kind);
            match reattach_mode(rt, prior.as_deref(), typed, &kind) {
                Reattach::Blocked => {
                    lock(&hub.state).main_blocked_types.insert(kind);
                }
                Reattach::Reattach(id) => {
                    known.insert(kind, id.clone());
                    to_arm.push((config, Some(id)));
                }
                Reattach::Fresh => to_arm.push((config, None)),
            }
        }
        {
            let mut state = lock(&hub.state);
            for (kind, id) in &known {
                state.main_pointers.entry(kind.clone()).or_insert_with(|| id.clone());
            }
        }
        for (config, reattach) in to_arm.into_iter().take(capacity) {
            hub.arm(rt, MAIN, None, &definition.agent_type, None, config, None, None, reattach, None).await;
        }
        lock(&hub.state).main_ensure_in_flight = false;
    }

    pub async fn arm_spawned(rt: &Arc<Runtime>, spawned: &AgentDef, task_id: &str, name: &str) {
        let hub = rt.observers.clone();
        if !hub.is_bound() {
            return;
        }
        let spawner_key = rt.agent_task_id().unwrap_or(MAIN).to_owned();
        let active = crate::agents::discover(&rt.cwd());
        let spawned_is_observer = hub.is_observer_agent(Some(task_id)) || hub.is_observer_agent(rt.agent_task_id());
        let mut plans: Vec<(Config, Option<(String, Arc<Pairing>)>)> = Vec::new();
        if spawned.observer.is_some() {
            for config in Hub::declared_configs(spawned, &active, false) {
                plans.push((config, None));
            }
        } else {
            for parent in hub.pairings_for(&spawner_key) {
                if let Some(config) = hub.inherit(&parent, spawned, spawned_is_observer) {
                    plans.push((config, Some((spawner_key.clone(), parent))));
                }
            }
        }
        if plans.is_empty() {
            return;
        }
        let declared = spawned.observer.as_deref().map(declared_names).unwrap_or_default();
        if declared.len() > 1 {
            let ids: serde_json::Map<String, Value> = declared.iter().map(|kind| (kind.clone(), json!(new_observer_id()))).collect();
            crate::tools::task::merge_agent_sidecar(rt, task_id, &json!({"agentType": spawned.agent_type, "observerTaskIds": ids}));
        }
        for (config, inherited_from) in plans {
            let admission = inherited_from.as_ref().and_then(|(_, parent)| parent.admission.as_ref().map(|admission| admission.inherit(&envelope_name(name))));
            let persisted = inherited_from.as_ref().map(|(_, parent)| parent.arming_mode.clone());
            hub.arm(
                rt, task_id, Some(task_id), name, Some(&spawned.agent_type), config, admission, persisted, None,
                inherited_from.as_ref().map(|(key, parent)| (key.as_str(), parent)),
            ).await;
        }
    }

    pub async fn rearm_resumed(rt: &Arc<Runtime>, restored: &AgentDef, task_id: &str, name: &str) {
        let hub = rt.observers.clone();
        let Some(declaration) = restored.observer.as_deref() else { return };
        if !hub.is_bound() {
            return;
        }
        let declared = declared_names(declaration);
        let paired = hub.pairings_for(task_id);
        let sidecar = crate::tools::task::read_agent_sidecar(rt, task_id).ok().flatten().unwrap_or_else(|| json!({}));
        let on_record: HashMap<String, String> = sidecar.get("observerTaskIds").and_then(Value::as_object)
            .map(|map| map.iter().filter_map(|(kind, id)| id.as_str().map(|id| (kind.clone(), id.to_owned()))).collect())
            .unwrap_or_default();
        let untyped = sidecar.get("observerTaskId").and_then(Value::as_str).map(str::to_owned);
        let settled = settled_types(&declared, &paired, &HashSet::new(), &on_record);
        let capacity = if paired.is_empty() {
            MAX_PAIRINGS
        } else {
            1usize.saturating_sub(paired.len())
        };
        let active = crate::agents::discover(&rt.cwd());
        let configs: Vec<Config> = Hub::declared_configs(restored, &active, false).into_iter()
            .filter(|config| !settled.contains(&config.definition.agent_type)).collect();
        if configs.is_empty() || capacity == 0 {
            return;
        }
        let mode = match sidecar.get("armingPermissionMode").and_then(Value::as_str) {
            Some("bypassPermissions") | None => "default".to_owned(),
            Some(mode) => mode.to_owned(),
        };
        for config in configs.into_iter().take(capacity) {
            let kind = config.definition.agent_type.clone();
            let typed = on_record.contains_key(&kind);
            let prior = on_record.get(&kind).cloned().or_else(|| untyped.clone());
            let reattach = match reattach_mode(rt, prior.as_deref(), typed, &kind) {
                Reattach::Blocked => continue,
                Reattach::Reattach(id) => Some(id),
                Reattach::Fresh => None,
            };
            hub.arm(rt, task_id, Some(task_id), name, Some(&restored.agent_type), config, None, Some(mode.clone()), reattach, None).await;
        }
    }

    pub fn write_main_pointer(&self, rt: &Runtime, observer_type: &str, observer_task_id: &str) {
        let pointers = {
            let mut state = lock(&self.state);
            state.main_pointers.insert(observer_type.to_owned(), observer_task_id.to_owned());
            state.main_pointers.clone()
        };
        let live: Vec<Arc<Pairing>> = self.pairings_for(MAIN).into_iter().filter(|pairing| {
            let inner = lock(&pairing.inner);
            !inner.stopped_by_user && inner.state != State::Denied
        }).collect();
        let (id, kind) = live.iter().find(|pairing| pairing.observer_task_id() == observer_task_id).or_else(|| live.first())
            .map(|pairing| (pairing.observer_task_id(), pairing.observer_type.clone()))
            .unwrap_or_else(|| (observer_task_id.to_owned(), observer_type.to_owned()));
        let mut row = json!({"type": "observer-ref", "observerTaskId": id, "observerAgentType": kind});
        if pointers.len() > 1 {
            row["observerTaskIds"] = json!(pointers);
        }
        append_record(rt, None, row);
    }

    pub fn record_delivery(&self, rt: &Runtime, pairing: &Arc<Pairing>) {
        match &pairing.observed_task_id {
            Some(observed) => append_record(rt, Some(observed), json!({
                "observerTaskId": pairing.observer_task_id(),
                "observerAgentType": pairing.observer_type,
            })),
            None => {
                if self.pairings_for(MAIN).iter().any(|existing| Arc::ptr_eq(existing, pairing)) {
                    self.write_main_pointer(rt, &pairing.observer_type, &pairing.observer_task_id());
                }
            }
        }
    }

    pub fn stop_observer(&self, rt: &Runtime, observer_task_id: &str, agent_type: Option<&str>, from_sweep: bool) {
        let pairing = self.all_pairings().into_iter().find(|pairing| pairing.observer_task_id() == observer_task_id);
        if let Some(pairing) = &pairing {
            let mut inner = lock(&pairing.inner);
            inner.state = State::Stopped;
            inner.stopped_by_user = true;
            inner.buffer.clear();
        }
        let observer_type = pairing.as_ref().map(|pairing| pairing.observer_type.clone()).or_else(|| agent_type.map(str::to_owned));
        crate::tools::task::write_observer_tombstone(rt, observer_task_id, observer_type.as_deref());
        let Some(pairing) = pairing else { return };
        if pairing.via_worker.is_some() {
            return;
        }
        self.sweep_inherited(rt, pairing.report_target_task.as_deref(), Some(&pairing.observer_type));
        match &pairing.observed_task_id {
            None => {
                if !from_sweep {
                    self.write_main_pointer(rt, &pairing.observer_type, observer_task_id);
                }
            }
            Some(observed) => {
                crate::tools::task::merge_agent_sidecar(rt, observed, &json!({
                    "observerTaskId": observer_task_id,
                    "observerTaskIds": { pairing.observer_type.clone(): observer_task_id },
                }));
            }
        }
    }

    fn sweep_inherited(&self, rt: &Runtime, target: Option<&str>, observer_type: Option<&str>) {
        for pairing in self.all_pairings() {
            if pairing.via_worker.is_none() || pairing.state() != State::Armed || pairing.report_target_task.as_deref() != target {
                continue;
            }
            if observer_type.is_some_and(|kind| pairing.observer_type != kind) {
                continue;
            }
            let id = pairing.observer_task_id();
            self.stop_observer(rt, &id, Some(&pairing.observer_type), true);
        }
    }

    pub fn main_has_observers(&self) -> bool {
        let state = lock(&self.state);
        (state.main_ensure_in_flight && !state.main_slot_blocked)
            || state.pairings.values().flatten().any(|pairing| pairing.report_target_task.is_none() && pairing.state() == State::Armed)
    }

    pub fn kill_main(&self, rt: &Runtime) -> bool {
        if !self.main_has_observers() {
            return false;
        }
        let (all, at_gate, in_flight) = {
            let mut state = lock(&self.state);
            state.main_slot_blocked = true;
            (state.pairings.get(MAIN).cloned().unwrap_or_default(), state.main_at_gate.clone(), state.main_ensure_in_flight)
        };
        let live: Vec<Arc<Pairing>> = all.iter().filter(|pairing| pairing.state() != State::Denied).cloned().collect();
        for pairing in &live {
            let mut inner = lock(&pairing.inner);
            inner.state = State::Stopped;
            inner.stopped_by_user = true;
        }
        let mut types: Vec<String> = all.iter().filter(|pairing| pairing.state() == State::Denied).map(|pairing| pairing.observer_type.clone()).collect();
        types.extend(at_gate);
        if in_flight && live.len() + types.len() == 0 {
            types.push(MAIN.to_owned());
        }
        let mut stops: Vec<(String, String)> = live.iter().map(|pairing| (pairing.observer_task_id(), pairing.observer_type.clone())).collect();
        stops.extend(types.into_iter().map(|kind| (new_observer_id(), kind)));
        {
            let mut state = lock(&self.state);
            let blocked = state.main_blocked_types.clone();
            state.main_pointers.retain(|kind, _| blocked.contains(kind));
        }
        for (id, kind) in &stops {
            self.stop_observer(rt, id, Some(kind), true);
            lock(&self.state).main_pointers.insert(kind.clone(), id.clone());
        }
        if let Some((id, kind)) = stops.last() {
            self.write_main_pointer(rt, kind, id);
        }
        self.sweep_inherited(rt, None, None);
        true
    }
}

fn settled_types(declared: &[String], paired: &[Arc<Pairing>], blocked: &HashSet<String>, on_record: &HashMap<String, String>) -> HashSet<String> {
    let live = |pairing: &Arc<Pairing>| {
        let inner = lock(&pairing.inner);
        !inner.stopped_by_user && inner.state != State::Denied
    };
    let any_stopped = paired.iter().any(|pairing| lock(&pairing.inner).stopped_by_user);
    let none_live = !paired.iter().any(live) && (any_stopped || !blocked.is_empty());
    let mut settled: HashSet<String> = paired.iter().map(|pairing| pairing.observer_type.clone()).collect();
    settled.extend(blocked.iter().cloned());
    if none_live {
        settled.extend(declared.iter().filter(|kind| !on_record.contains_key(*kind)).cloned());
    }
    settled
}

#[derive(Default)]
pub struct MainRecord {
    pub untyped: Option<String>,
    pub ids: HashMap<String, String>,
}

pub fn read_main_record(rt: &Runtime) -> MainRecord {
    let mut record = MainRecord::default();
    let Ok(session_id) = rt.current_conversation_id() else { return record };
    let path = crate::config::project_dir(&rt.cwd()).join(format!("{session_id}.jsonl"));
    let Ok(text) = std::fs::read_to_string(path) else { return record };
    for line in text.lines().rev() {
        if !line.contains("\"observer-ref\"") {
            continue;
        }
        let Ok(row) = serde_json::from_str::<Value>(line) else { continue };
        if row.get("type").and_then(Value::as_str) != Some("observer-ref") || row.get("agentId").is_some() {
            continue;
        }
        record.untyped = row.get("observerTaskId").and_then(Value::as_str).map(str::to_owned);
        if let Some(map) = row.get("observerTaskIds").and_then(Value::as_object) {
            record.ids = map.iter().filter_map(|(kind, id)| id.as_str().map(|id| (kind.clone(), id.to_owned()))).collect();
        }
        break;
    }
    record
}

pub enum Reattach {
    Fresh,
    Blocked,
    Reattach(String),
}

pub fn reattach_mode(rt: &Runtime, prior: Option<&str>, typed: bool, declared: &str) -> Reattach {
    let Some(prior) = prior.filter(|id| crate::tools::task::is_agent_id(id)) else { return Reattach::Fresh };
    let tombstone = crate::tools::task::observer_tombstone_exists(rt, prior);
    let sidecar = match crate::tools::task::read_agent_sidecar(rt, prior) {
        Ok(sidecar) => sidecar,
        Err(_) if tombstone => return Reattach::Blocked,
        Err(_) => return Reattach::Fresh,
    };
    let agent_type = sidecar.as_ref().and_then(|meta| meta.get("agentType")).and_then(Value::as_str);
    let retyped = typed && agent_type.is_some_and(|kind| kind != declared);
    let stopped = sidecar.as_ref().and_then(|meta| meta.get("observerStopped")).and_then(Value::as_bool) == Some(true);
    if (tombstone || stopped) && !retyped {
        return Reattach::Blocked;
    }
    if agent_type != Some(declared) {
        return Reattach::Fresh;
    }
    if crate::tools::task::agent_transcript_exists(rt, prior) { Reattach::Reattach(prior.to_owned()) } else { Reattach::Fresh }
}

pub fn append_record(rt: &Runtime, agent_id: Option<&str>, mut row: Value) {
    if let Some(agent_id) = agent_id {
        row["agentId"] = json!(agent_id);
    }
    if row.get("type").is_none() {
        row["type"] = json!("observer-ref");
    }
    row["timestamp"] = json!(crate::transcript::now_iso());
    let Some((main, _)) = rt.observers.main_link() else { return };
    let mut guard = main.session.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(session) = guard.as_mut() {
        session.write_record(row);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{ContentBlock, Message};
    use crate::observer::tap::Tap;

    fn pairing(kind: &str, results: bool, depth: usize, fanout: bool) -> Arc<Pairing> {
        let mut definition = AgentDef::builtin();
        definition.agent_type = kind.to_owned();
        definition.observe_tool_results = if results { None } else { Some(false) };
        Arc::new(Pairing {
            observer_type: kind.to_owned(),
            definition,
            observed_name: "worker".into(),
            observed_task_id: None,
            report_target_task: None,
            report_target_name: "worker".into(),
            via_worker: None,
            coordinator_task: None,
            fanout_to_subagents: fanout,
            fanout_depth: depth,
            message: None,
            arming_mode: "default".into(),
            admission: None,
            reports: Mutex::new(HashSet::new()),
            inner: Mutex::new(Inner {
                state: State::Armed,
                stopped_by_user: false,
                observer_task_id: new_observer_id(),
                first_run_done: false,
                delivering: false,
                buffer: Vec::new(),
                opens_turn_unsent: false,
                last_trigger: None,
            }),
        })
    }

    fn call() -> Message {
        Message::assistant_blocks(vec![ContentBlock::ToolUse { id: "t1".into(), name: "Read".into(), input: json!({"file_path": "/x"}) }])
    }
    fn result(text: &str) -> Message {
        Message::user_blocks(vec![ContentBlock::ToolResult { tool_use_id: "t1".into(), content: json!(text), is_error: None }])
    }
    fn texts(pairing: &Arc<Pairing>) -> Vec<String> {
        let inner = lock(&pairing.inner);
        let options = pairing.digest_options();
        inner.buffer.iter().map(|segment| digest::build(std::slice::from_ref(segment), "N", &options).text).collect()
    }

    #[test]
    fn names_are_limited_and_distinct() {
        assert_eq!(declared_names(" a, b ,,a, c, d, e, f"), vec!["a", "b", "c", "d"]);
        assert_eq!(declared_names(&format!("{},ok", "x".repeat(1025))), vec!["ok"]);
    }

    #[test]
    fn envelope_names_keep_only_tag_safe_characters() {
        assert_eq!(envelope_name("a b/é"), "a-b--");
        assert_eq!(envelope_name(""), "agent");
    }

    #[test]
    fn ids_look_like_agent_ids() {
        assert!(crate::tools::task::is_agent_id(&new_observer_id()));
    }

    #[test]
    fn a_pairing_replaces_its_own_type_and_the_pointer_follows() {
        let hub = Hub::new();
        let first = pairing("review", true, 0, true);
        let second = pairing("review", true, 0, true);
        hub.install(MAIN, first.clone());
        hub.install(MAIN, pairing("audit", true, 0, true));
        hub.install(MAIN, second.clone());
        let kept = hub.pairings_for(MAIN);
        assert_eq!(kept.len(), 2);
        assert!(kept.iter().any(|pairing| Arc::ptr_eq(pairing, &second)));
        assert!(!kept.iter().any(|pairing| Arc::ptr_eq(pairing, &first)));
        assert!(hub.is_observer_pairing(&second.observer_task_id()));
        assert!(!hub.is_observer_pairing(&first.observer_task_id()));
    }

    #[test]
    fn the_tap_hands_each_round_over_and_closes_the_turn() {
        let hub = Hub::new();
        let watcher = pairing("review", true, 0, true);
        hub.install(MAIN, watcher.clone());
        let mut messages = vec![Message::user("Read fixture.txt")];
        let mut tap = Tap::open(&hub, MAIN, &messages, 0).expect("armed pairing taps the run");
        tap.request_start(&messages);
        assert!(lock(&watcher.inner).buffer.is_empty(), "the first request only opens the segment");
        messages.push(call());
        messages.push(result("1\tcontent"));
        tap.request_start(&messages);
        messages.push(Message::assistant_blocks(vec![ContentBlock::text("done")]));
        tap.finish(Some(&messages), "completed");
        let rounds = texts(&watcher);
        assert_eq!(rounds.len(), 2);
        assert!(rounds[0].contains("<user-message nonce=\"N\">\nRead fixture.txt\n</user-message>"));
        assert!(rounds[0].contains("<tool-call nonce=\"N\" name=\"Read\">"));
        assert!(rounds[0].contains("<tool-result nonce=\"N\">\n1\tcontent\n</tool-result>"));
        assert!(!rounds[0].contains("turn-ended"));
        assert!(!rounds[1].contains("user-message"), "only the segment that opens a turn names its trigger");
        assert!(rounds[1].contains("done") && rounds[1].contains("<turn-ended nonce=\"N\" reason=\"completed\" />"));
        assert_eq!(lock(&watcher.inner).last_trigger.as_deref(), Some("Read fixture.txt"));
    }

    #[test]
    fn an_observer_that_leaves_results_out_never_sees_them() {
        let hub = Hub::new();
        let watcher = pairing("review", false, 0, true);
        hub.install(MAIN, watcher.clone());
        let mut messages = vec![Message::user("go"), call(), result("secret")];
        let mut tap = Tap::open(&hub, MAIN, &messages, 0).unwrap();
        tap.request_start(&messages);
        messages.push(call());
        tap.finish(Some(&messages), "completed");
        let rounds = texts(&watcher).join("\n");
        assert!(rounds.contains("tool-call") && !rounds.contains("secret") && !rounds.contains("tool-result"));
    }

    #[test]
    fn a_turn_a_report_started_is_not_observed_back() {
        let hub = Hub::new();
        let watcher = pairing("review", true, 0, true);
        hub.install(MAIN, watcher.clone());
        let framed = crate::observer::report::frame("review", "look again", None);
        lock(&watcher.reports).insert(framed.clone());
        let wire = crate::observer::report::wire_text(&framed, "observer:review", false);
        assert!(Tap::open(&hub, MAIN, &[Message::user(wire)], 0).is_none());
        let other = pairing("audit", true, 0, true);
        hub.install(MAIN, other);
        assert!(Tap::open(&hub, MAIN, &[Message::user(crate::observer::report::wire_text(&framed, "observer:review", false))], 0).is_none());
    }

    #[test]
    fn a_pairing_armed_after_the_segment_opened_misses_it_and_a_stopped_one_is_skipped() {
        let hub = Hub::new();
        let early = pairing("review", true, 0, true);
        hub.install(MAIN, early.clone());
        let messages = vec![Message::user("go")];
        let mut tap = Tap::open(&hub, MAIN, &messages, 0).unwrap();
        let late = pairing("audit", true, 0, true);
        hub.install(MAIN, late.clone());
        tap.finish(Some(&messages), "completed");
        assert_eq!(lock(&early.inner).buffer.len(), 1);
        assert!(lock(&late.inner).buffer.is_empty());
        lock(&early.inner).state = State::Stopped;
        let mut tap = Tap::open(&hub, MAIN, &messages, 0).unwrap();
        tap.finish(Some(&messages), "completed");
        assert_eq!(lock(&early.inner).buffer.len(), 1, "a stopped pairing takes nothing more");
    }

    #[test]
    fn inheritance_stops_at_the_depth_cap_and_never_chains() {
        let hub = Hub::new();
        let capped = pairing("review", true, FANOUT_DEPTH, true);
        let mut worker = AgentDef::builtin();
        worker.agent_type = "worker".into();
        assert!(hub.inherit(&capped, &worker, false).is_none());
        let open = pairing("review", true, 0, true);
        assert!(hub.inherit(&open, &worker, true).is_none(), "an observer is not observed");
        let mut same = AgentDef::builtin();
        same.agent_type = "review".into();
        assert!(hub.inherit(&open, &same, false).is_none(), "the observer type itself is not observed");
        let silent = pairing("review", true, 0, false);
        assert!(hub.inherit(&silent, &worker, false).is_none());
        lock(&open.inner).state = State::Stopped;
        assert!(hub.inherit(&open, &worker, false).is_none());
    }

    #[test]
    fn stopped_by_the_user_pairings_keep_a_declaration_settled() {
        let stopped = pairing("review", true, 0, true);
        lock(&stopped.inner).stopped_by_user = true;
        lock(&stopped.inner).state = State::Stopped;
        let declared = vec!["review".to_owned(), "audit".to_owned()];
        let on_record: HashMap<String, String> = HashMap::from([("review".to_owned(), "a0".to_owned())]);
        let settled = settled_types(&declared, &[stopped], &HashSet::new(), &on_record);
        assert!(settled.contains("review"));
        assert!(settled.contains("audit"), "no live pairing and one stopped: the rest stay unpaired");
        let live = settled_types(&declared, &[pairing("review", true, 0, true)], &HashSet::new(), &HashMap::new());
        assert!(live.contains("review") && !live.contains("audit"));
    }
}
