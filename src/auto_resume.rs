use std::collections::{HashSet, VecDeque};
use std::sync::Mutex;

use serde_json::Value;

use crate::oauth::{account_now, login_since, LoginSince};
use crate::quota_state::{self, Limits};

pub const RESUME_PROMPT: &str = "Your claude.ai usage limit has reset. Continue the task you were working on when the limit was reached; do not repeat work that is already complete.";
pub const EARLY_PROMPT: &str = "Your claude.ai usage is available again before the usage-limit reset. Continue the task you were working on when the limit was reached; do not repeat work that is already complete.";
const CONTINUATION_CAP: u32 = 3;
const REARM_SPACING_MS: [f64; 2] = [60_000.0, 300_000.0];
const JITTER_MIN_MS: f64 = 30_000.0;
const JITTER_MAX_MS: f64 = 90_000.0;
const GRACE_MS: f64 = 1_800_000.0;
const GRACE_FLOOR_MS: f64 = 60_000.0;
const DURATION_CAP_MS: f64 = 21_600_000.0;
const AUTO_HORIZON_MS: f64 = 86_400_000.0;
const MISSING_LOGIN_SLACK_MS: f64 = 60_000.0;
pub const TICK_MS: f64 = crate::usage_limits::limit_ui::TICK_MS;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Phase {
    Idle,
    Armed { resets_at: f64, fire_at_ms: f64, rearms: u32 },
    Stale,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Origin {
    Dialog,
    Auto,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Event {
    Armed,
    AutoArmed,
    Rearmed,
    TakenOver,
    Cancelled,
    FiredNow,
    Stale,
    Disabled,
    HorizonExceeded,
    ContinuationDropped,
    CapExhausted,
    LoginChanged,
    WorkflowHeld,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cancel {
    Escape,
    CtrlC,
    KillAgentsChord,
    Dialog,
    LowPriority,
    JuniperTide,
    CedarEmber,
    ModelSwitch,
    AccountSwitch,
    ConversationReset,
    BackgroundHandoff,
    Relaunch,
    DesktopHandoff,
    CloudHandoff,
    ProcessExit,
}

impl Cancel {
    fn announced(self) -> bool {
        matches!(self, Cancel::Escape | Cancel::CtrlC | Cancel::KillAgentsChord)
    }

    fn clears_dedupe(self) -> bool {
        !matches!(self, Cancel::Escape | Cancel::CtrlC | Cancel::KillAgentsChord | Cancel::Dialog)
    }

    pub fn handoff_notice(self) -> Option<&'static str> {
        Some(match self {
            Cancel::BackgroundHandoff => "Automatic continue cancelled \u{b7} this session moved to the background, so the task will not resume on its own when the usage limit resets",
            Cancel::Relaunch => "Automatic continue cancelled \u{b7} MikMik relaunched during the wait, so the task will not resume on its own when the usage limit resets (send a prompt then to continue)",
            Cancel::DesktopHandoff => "Automatic continue cancelled \u{b7} this session moved to Claude Desktop, so the task will not resume on its own when the usage limit resets (continue it there)",
            Cancel::CloudHandoff => "Automatic continue cancelled \u{b7} sending this session to the cloud, so the task will not resume here on its own when the usage limit resets (continue it in the cloud session)",
            Cancel::ProcessExit => "Automatic continue cancelled \u{b7} MikMik exited during the wait, so the task will not resume on its own when the usage limit resets (send a prompt after the reset to continue)",
            _ => return None,
        })
    }
}

pub const CANCELLED_CLAUSE: &str =
    "the automatic continue at the usage-limit reset was cancelled (/rate-limit-options to wait again)";
pub const CANCELLED_SENTENCE: &str =
    "The automatic continue at the usage-limit reset was cancelled (/rate-limit-options to wait again).";
pub const CANCELLED_ON_EXIT: &str = "Automatic continue at the usage-limit reset was cancelled.";

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Claim {
    Continuation { queried: bool },
    Takeover,
}

struct State {
    phase: Phase,
    rearms: u32,
    continuations: u32,
    armed_at_ms: f64,
    armed_for: Option<String>,
    handoff: bool,
    last_resets_at: f64,
    last_observed_ms: Option<f64>,
    origin: Origin,
    slept_through: bool,
    queued: Option<String>,
    continuation_pending: bool,
    claim: Option<Claim>,
    armed_reset_keys: HashSet<u64>,
    auto_arm_dedupe: HashSet<u64>,
    started: bool,
    confirming: bool,
    events: VecDeque<Event>,
    human_prompts: u64,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

static REFUSAL: Mutex<Option<Limits>> = Mutex::new(None);

pub fn note_refusal(limits: Limits) {
    *REFUSAL.lock().unwrap_or_else(|error| error.into_inner()) = Some(limits);
}

pub fn take_refusal() -> Option<Limits> {
    REFUSAL.lock().unwrap_or_else(|error| error.into_inner()).take()
}

fn with<T>(f: impl FnOnce(&mut State) -> T) -> T {
    let mut guard = STATE.lock().unwrap_or_else(|error| error.into_inner());
    f(guard.get_or_insert_with(idle_state))
}

fn idle_state() -> State {
    State {
        phase: Phase::Idle,
        rearms: 0,
        continuations: 0,
        armed_at_ms: 0.0,
        armed_for: None,
        handoff: false,
        last_resets_at: 0.0,
        last_observed_ms: None,
        origin: Origin::Dialog,
        slept_through: false,
        queued: None,
        continuation_pending: false,
        claim: None,
        armed_reset_keys: HashSet::new(),
        auto_arm_dedupe: HashSet::new(),
        started: false,
        confirming: false,
        events: VecDeque::new(),
        human_prompts: 0,
    }
}

fn key(seconds: f64) -> u64 {
    seconds.to_bits()
}

fn heron() -> serde_json::Map<String, Value> {
    match crate::config::growthbook_feature("tengu_marble_heron") {
        Some(Value::Object(config)) => config,
        _ => serde_json::Map::new(),
    }
}

fn on(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => value.is_none(),
        Some(Value::String(text)) => {
            let text = text.trim().to_lowercase();
            !text.is_empty() && text != "false" && text != "0"
        }
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
        Some(_) => true,
    }
}

pub fn enabled() -> bool {
    match crate::config::growthbook_feature("tengu_marble_heron") {
        Some(Value::Object(config)) => on(config.get("enabled")),
        other => on(other.as_ref()),
    }
}

fn duration(value: Option<&Value>, fallback: f64, floor: f64) -> f64 {
    let number = match value {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(text)) => Some(quota_state::js_number(text)),
        _ => None,
    };
    match number.filter(|n| n.is_finite() && *n >= 0.0) {
        Some(n) => (n + 0.5).floor().max(floor).min(DURATION_CAP_MS),
        None => fallback,
    }
}

pub fn setting_on(cwd: &std::path::Path) -> bool {
    const KEY: &str = "autoContinueAtUsageLimit";
    let by_source = crate::config::setting_by_source(KEY);
    let pick = |name: &str| by_source.iter().find(|(source, _)| source == name).map(|(_, value)| value.clone());
    let user = crate::config::read_config_root().get(KEY).cloned();
    if let Some(value) = pick("policySettings").or_else(|| pick("flagSettings")).or(user.clone()) {
        return crate::usage_credits::truthy(Some(&value));
    }
    let named = |path: std::path::PathBuf| match std::fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(value) => Some(value.get(KEY).is_some()),
            Err(_) => None,
        },
        Err(_) => Some(false),
    };
    let project = named(cwd.join(".claude").join("settings.json"));
    let local = named(crate::config::local_settings_file(cwd));
    let present = project == Some(true) || local == Some(true) || !by_source.is_empty();
    let unknowable = project.is_none() || local.is_none();
    !present && !unknowable
}

fn surface_allows() -> bool {
    with(|state| state.started) && !crate::bg_rv::background_session()
}

fn credits_required(limits: &Limits) -> bool {
    limits.status == "rejected"
        && limits.error_code.as_deref() == Some("credits_required")
        && matches!(limits.rate_limit_type.as_deref(), None | Some("overage"))
}

pub fn eligible(limits: &Limits) -> bool {
    crate::tools::remote_trigger::claude_ai_subscriber()
        && crate::config::global_oauth_account()
            .and_then(|account| account.get("billingType").and_then(Value::as_str).map(str::to_string))
            .as_deref()
            != Some("usage_based")
        && limits.blocks_until_reset()
        && !credits_required(limits)
        && surface_allows()
        && enabled()
}

fn blocks_main_model(window: Option<&str>, model: &str) -> bool {
    let pair = crate::plan_model::pair(model.trim_end_matches("[1m]"));
    let runs = |family: &str| pair.map_or_else(|| crate::model::canonical(model).contains(family), |pair| pair.uses(family));
    match window {
        Some("five_hour" | "seven_day" | "overage") => true,
        Some("seven_day_opus") => runs("opus"),
        Some("seven_day_sonnet") => runs("sonnet"),
        Some("seven_day_overage_included") => runs("fable"),
        _ => false,
    }
}

pub fn armed() -> bool {
    with(|state| matches!(state.phase, Phase::Armed { .. }))
}

pub fn phase() -> Phase {
    with(|state| state.phase)
}

pub fn auto_armed() -> bool {
    with(|state| matches!(state.phase, Phase::Armed { .. }) && state.origin == Origin::Auto)
}

pub fn armed_for(resets_at: f64) -> bool {
    with(|state| state.armed_reset_keys.contains(&key(resets_at)))
}

fn live(state: &State) -> bool {
    matches!(state.phase, Phase::Armed { .. } | Phase::Stale) || state.claim.is_some() || state.continuation_pending
}

pub fn active() -> bool {
    with(|state| live(state))
}

pub fn waiting() -> bool {
    with(|state| matches!(state.phase, Phase::Armed { .. } | Phase::Stale) || state.queued.is_some())
}

pub fn continuation_queued() -> bool {
    with(|state| state.queued.is_some())
}

pub fn host_blocks() -> bool {
    crate::bridge::repl::enabled() || crate::bg_rv::background_session()
}

pub fn take_event() -> Option<Event> {
    with(|state| state.events.pop_front())
}

pub fn note_typed_prompt() {
    with(|state| state.human_prompts += 1);
}

pub fn human_prompts() -> u64 {
    with(|state| state.human_prompts)
}

pub fn announce_workflow_held() {
    with(|state| state.events.push_back(Event::WorkflowHeld));
}

pub fn auto_arm_on() -> bool {
    on(heron().get("autoArm"))
}

pub fn take_continuation() -> Option<String> {
    with(|state| state.queued.take())
}

pub fn start() {
    with(|state| state.started = true);
}

fn jitter_ms() -> f64 {
    let config = heron();
    let low = duration(config.get("jitterMinMs"), JITTER_MIN_MS, 0.0);
    let high = duration(config.get("jitterMaxMs"), JITTER_MAX_MS, 0.0).max(low);
    let unit = (quota_state::now_ms() * 7919.0).fract().abs();
    (low + unit * (high - low) + 0.5).floor()
}

fn arm(state: &mut State, resets_at: f64, rearm: Option<u32>, now_ms: f64, origin: Origin) {
    state.queued = None;
    state.continuation_pending = false;
    state.origin = origin;
    state.last_resets_at = resets_at;
    state.auto_arm_dedupe.insert(key(resets_at));
    state.armed_reset_keys.insert(key(resets_at));
    let current = quota_state::current();
    if let Some(at) = current.resets_at.filter(|_| current.status == "rejected") {
        state.armed_reset_keys.insert(key(at));
    }
    state.claim = None;
    state.slept_through = false;
    state.last_observed_ms = Some(now_ms);
    let mut fire_at = resets_at * 1000.0 + jitter_ms();
    if let Some(index) = rearm {
        let spacing = REARM_SPACING_MS[(index as usize).min(REARM_SPACING_MS.len() - 1)];
        fire_at = fire_at.max(now_ms + spacing);
    }
    state.phase = Phase::Armed { resets_at, fire_at_ms: fire_at, rearms: state.rearms };
}

fn offer(state: &mut State, limits: &Limits, now_ms: f64, origin: Origin) {
    state.rearms = 0;
    if origin == Origin::Dialog {
        state.continuations = 0;
    }
    state.armed_at_ms = now_ms;
    state.armed_for = account_now();
    arm(state, limits.resets_at.unwrap_or(0.0), None, now_ms, origin);
    state.events.push_back(Event::Armed);
}

pub fn arm_from_dialog(limits: &Limits) -> bool {
    if !eligible(limits) {
        return false;
    }
    with(|state| offer(state, limits, quota_state::now_ms(), Origin::Dialog));
    true
}

pub fn auto_arm(limits: &Limits, cwd: &std::path::Path, model: &str) -> bool {
    if !eligible(limits) || with(|state| state.handoff) || !setting_on(cwd) || !on(heron().get("autoArm")) {
        return false;
    }
    if host_blocks() {
        return false;
    }
    let now = quota_state::now_ms();
    let resets_at = limits.resets_at.unwrap_or(0.0);
    if resets_at * 1000.0 - now > AUTO_HORIZON_MS {
        return false;
    }
    let window = limits.rate_limit_type.as_deref();
    if matches!(window, Some("seven_day_opus" | "seven_day_sonnet")) && !blocks_main_model(window, model) {
        return false;
    }
    with(|state| {
        if live(state) || state.auto_arm_dedupe.contains(&key(resets_at)) {
            return false;
        }
        if state.continuations >= CONTINUATION_CAP {
            state.auto_arm_dedupe.insert(key(resets_at));
            stop(state, Event::CapExhausted);
            return false;
        }
        offer(state, limits, now, Origin::Auto);
        state.events.push_back(Event::AutoArmed);
        true
    })
}

fn stop(state: &mut State, event: Event) {
    reset_episode(state);
    state.phase = Phase::Idle;
    state.events.push_back(event);
}

fn reset_episode(state: &mut State) {
    state.rearms = 0;
    state.last_resets_at = 0.0;
    state.origin = Origin::Dialog;
    state.last_observed_ms = None;
    state.claim = None;
    state.queued = None;
    state.continuation_pending = false;
}

fn switched_off(state: &mut State, cwd: Option<&std::path::Path>, allow_missing: bool) -> bool {
    if !enabled() {
        stop(state, Event::Disabled);
        return true;
    }
    if state.origin == Origin::Auto && cwd.is_some_and(|cwd| !setting_on(cwd)) {
        stop(state, Event::Disabled);
        return true;
    }
    match login_since(state.armed_for.as_deref()) {
        LoginSince::Other => {}
        LoginSince::Missing if !allow_missing => {}
        _ => return false,
    }
    state.auto_arm_dedupe.clear();
    stop(state, Event::LoginChanged);
    true
}

pub fn cancel(reason: Cancel) {
    with(|state| {
        if live(state) {
            let current = quota_state::current();
            if let Some(at) = current.resets_at.filter(|_| current.status == "rejected") {
                state.armed_reset_keys.insert(key(at));
            }
        }
        if reason.clears_dedupe() {
            state.auto_arm_dedupe.clear();
        }
        let was_waiting = matches!(state.phase, Phase::Armed { .. } | Phase::Stale) || state.queued.is_some();
        reset_episode(state);
        state.phase = Phase::Idle;
        if was_waiting && reason.announced() {
            state.events.push_back(Event::Cancelled);
        }
    });
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Tick {
    Idle,
    Pending,
    Stale,
    Fired,
}

fn queue(state: &mut State, text: String) {
    state.continuations += 1;
    state.queued = Some(text);
    state.continuation_pending = true;
    state.claim = None;
}

fn resume_text(model: &str) -> String {
    let config = crate::config::growthbook_feature("tengu_lantern_wick_resume_by_model");
    let canonical = crate::model::canonical(model);
    config
        .as_ref()
        .and_then(|config| {
            [model, canonical.as_str(), "default"].iter().find_map(|name| config.get(*name).and_then(Value::as_str).map(str::to_string))
        })
        .filter(|text| !text.trim().is_empty())
        .unwrap_or_else(|| RESUME_PROMPT.to_string())
}

pub fn tick(now_ms: f64, busy: bool, cwd: &std::path::Path, model: &str) -> Tick {
    with(|state| {
        let Phase::Armed { fire_at_ms, .. } = state.phase else { return Tick::Idle };
        let early = state.last_observed_ms.unwrap_or(now_ms) < fire_at_ms + MISSING_LOGIN_SLACK_MS;
        if switched_off(state, Some(cwd), early) {
            return Tick::Idle;
        }
        let last = state.last_observed_ms.unwrap_or(fire_at_ms);
        state.last_observed_ms = Some(now_ms);
        let grace = duration(heron().get("graceMs"), GRACE_MS, GRACE_FLOOR_MS);
        if now_ms - last > grace && now_ms >= fire_at_ms {
            state.slept_through = true;
        }
        if busy || now_ms < fire_at_ms || login_since(state.armed_for.as_deref()) == LoginSince::Missing {
            return Tick::Pending;
        }
        if state.slept_through {
            state.slept_through = false;
            state.phase = Phase::Stale;
            state.events.push_back(Event::Stale);
            return Tick::Stale;
        }
        queue(state, resume_text(model));
        state.phase = Phase::Idle;
        Tick::Fired
    })
}

pub fn stale_continuation(model: &str) -> Option<String> {
    with(|state| (state.phase == Phase::Stale && !switched_off(state, None, false)).then(|| resume_text(model)))
}

pub fn turn_started(human: bool, continuation: bool) {
    with(|state| {
        if human && !continuation {
            state.continuations = 0;
        }
        if human && (matches!(state.phase, Phase::Armed { .. } | Phase::Stale) || state.continuation_pending) && !continuation {
            state.queued = None;
            state.continuation_pending = false;
            state.last_observed_ms = None;
            state.phase = Phase::Idle;
            state.claim = Some(Claim::Takeover);
        } else if continuation {
            state.claim = Some(Claim::Continuation { queried: true });
        }
    });
}

pub fn turn_ended(queried: bool) {
    with(|state| {
        let Some(claim) = state.claim.take() else { return };
        if state.phase != Phase::Idle {
            return;
        }
        reset_episode(state);
        if matches!(claim, Claim::Continuation { .. }) && !queried {
            state.events.push_back(Event::ContinuationDropped);
        }
    });
}

pub fn on_quota_rejected(limits: &Limits, main_thread: bool) {
    if !limits.blocks_until_reset() || !surface_allows() {
        return;
    }
    let model = crate::plan_model::setting().unwrap_or_default();
    let resets_at = limits.resets_at.unwrap_or(0.0);
    let blocks = blocks_main_model(limits.rate_limit_type.as_deref(), &model);
    with(|state| {
        if live(state) && blocks {
            state.auto_arm_dedupe.insert(key(resets_at));
        }
        if let Phase::Armed { fire_at_ms, .. } = state.phase {
            if resets_at * 1000.0 > fire_at_ms && blocks {
                rearm(state, resets_at, None);
            }
            return;
        }
        if state.queued.is_some() || state.phase == Phase::Stale || !main_thread {
            return;
        }
        let Some(claim) = state.claim else { return };
        if claim == Claim::Takeover {
            state.rearms = 0;
            let at = if blocks { resets_at } else { state.last_resets_at };
            if rearm(state, at, None) && state.origin == Origin::Auto {
                state.events.push_back(Event::TakenOver);
            }
            return;
        }
        if credits_required(limits) && state.origin == Origin::Dialog {
            reset_episode(state);
            return;
        }
        if state.continuations >= CONTINUATION_CAP {
            state.auto_arm_dedupe.insert(key(resets_at));
            stop(state, Event::CapExhausted);
            return;
        }
        let index = state.rearms;
        state.rearms += 1;
        rearm(state, resets_at, Some(index));
    });
}

fn rearm(state: &mut State, resets_at: f64, index: Option<u32>) -> bool {
    if switched_off(state, None, true) {
        return false;
    }
    let now = quota_state::now_ms();
    if state.origin == Origin::Auto && resets_at * 1000.0 - now > AUTO_HORIZON_MS {
        stop(state, Event::HorizonExceeded);
        return false;
    }
    let origin = state.origin;
    arm(state, resets_at, index, now, origin);
    state.events.push_back(Event::Rearmed);
    true
}
static RECHECK_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn request_recheck() {
    RECHECK_REQUESTED.store(true, std::sync::atomic::Ordering::SeqCst);
}

pub fn take_recheck_request() -> bool {
    RECHECK_REQUESTED.swap(false, std::sync::atomic::Ordering::SeqCst)
}

pub async fn recheck(api: &crate::api::ApiClient, model: &str) {
    let proceed = with(|state| {
        if !matches!(state.phase, Phase::Armed { .. }) || state.confirming {
            return false;
        }
        state.confirming = true;
        true
    });
    if !proceed {
        return;
    }
    let answer = if crate::plan_model::setting_upgrades() { None } else { crate::quota::probe(api, model).await };
    with(|state| {
        state.confirming = false;
        if !matches!(state.phase, Phase::Armed { .. }) || switched_off(state, None, true) {
            return;
        }
        let Some(limits) = answer else { return };
        if limits.status == "rejected" && !limits.is_using_overage && !limits.overage_in_use {
            return;
        }
        queue(state, EARLY_PROMPT.to_string());
        state.last_observed_ms = None;
        state.phase = Phase::Idle;
        state.events.push_back(Event::FiredNow);
    });
}

fn armed_resets_at(phase: Phase) -> Option<f64> {
    match phase {
        Phase::Armed { resets_at, .. } => Some(resets_at),
        _ => None,
    }
}

pub fn started_line(now_ms: f64) -> String {
    crate::usage_limits::limit_ui::started_line(armed_resets_at(phase()), now_ms)
}

pub fn rearmed_line(now_ms: f64) -> String {
    crate::usage_limits::limit_ui::rearmed_line(armed_resets_at(phase()), now_ms)
}

pub fn footer(phase: Phase, reset_passed: bool) -> Option<(String, String)> {
    crate::usage_limits::limit_ui::footer(phase == Phase::Stale, armed_resets_at(phase), reset_passed)
}

pub const CANCELLED_FEEDBACK: &str = "Automatic continue cancelled \u{b7} /rate-limit-options to wait again";

pub fn event_notice(event: Event, now_ms: f64) -> Option<(String, bool)> {
    use crate::usage_limits::limit_ui::{LOGIN_CHANGED, WORKFLOW_HELD};
    Some(match event {
        Event::Armed | Event::Rearmed => return None,
        Event::TakenOver => (rearmed_line(now_ms), false),
        Event::Cancelled => (CANCELLED_FEEDBACK.into(), false),
        Event::AutoArmed => (started_line(now_ms), false),
        Event::FiredNow => ("Usage limit available again \u{b7} continuing now".into(), false),
        Event::Stale => ("Usage limit has reset \u{b7} Press enter to continue".into(), false),
        Event::Disabled => (
            format!(
                "Automatic continue was turned off \u{b7} this task will not resume on its own{}",
                if enabled() { " (/rate-limit-options to wait anyway)" } else { "" }
            ),
            true,
        ),
        Event::LoginChanged => (LOGIN_CHANGED.into(), true),
        Event::WorkflowHeld => (WORKFLOW_HELD.into(), true),
        Event::HorizonExceeded => ("Automatic continue stopped \u{b7} the usage limit now resets more than 24 hours out, so this task will not resume on its own (/rate-limit-options to wait anyway)".into(), true),
        Event::ContinuationDropped => ("Automatic continue did not run \u{b7} the continuation was blocked before it reached the model, so this task did not resume on its own \u{b7} send a prompt to continue".into(), true),
        Event::CapExhausted => ("Automatic continue stopped after repeated usage limit hits \u{b7} This task will not resume on its own (/rate-limit-options to try again)".into(), true),
    })
}

pub fn event_notification(event: Event) -> Option<(&'static str, &'static str)> {
    use crate::usage_limits::limit_ui::{LOGIN_CHANGED, WORKFLOW_HELD};
    Some(match event {
        Event::FiredNow => ("Usage limit available \u{2014} MikMik is continuing your task", "quota_auto_resume_fired"),
        Event::Stale => ("Usage limit reset \u{2014} press enter to continue", "quota_auto_resume_stale"),
        Event::Disabled => ("Automatic continue was turned off \u{2014} the task will not resume on its own", "quota_auto_resume_disabled"),
        Event::LoginChanged => (LOGIN_CHANGED, "quota_auto_resume_disabled"),
        Event::WorkflowHeld => (WORKFLOW_HELD, "quota_auto_resume_disabled"),
        Event::HorizonExceeded => (
            "Automatic continue stopped \u{2014} the usage limit now resets more than 24 hours out; the task will not resume on its own",
            "quota_auto_resume_disabled",
        ),
        Event::ContinuationDropped => (
            "Automatic continue did not run \u{2014} the continuation was blocked before it reached the model; send a prompt to continue",
            "quota_auto_resume_disabled",
        ),
        Event::CapExhausted => (
            "Automatic continue stopped after repeated usage-limit hits \u{2014} the task will not resume on its own",
            "quota_auto_resume_disabled",
        ),
        _ => return None,
    })
}

pub const FIRED_NOTICE: &str = "Usage limit reset \u{b7} Continuing automatically";
pub const FIRED_NOTIFICATION: &str = "Usage limit reset \u{2014} MikMik is continuing your task";

pub fn handoff(reason: Cancel) -> bool {
    let live = with(|state| {
        state.handoff = true;
        live(state)
    });
    if !live {
        return false;
    }
    let was_waiting = waiting();
    cancel(reason);
    was_waiting
}

pub fn handoff_done() {
    with(|state| state.handoff = false);
}

pub fn handoff_in_progress() -> bool {
    with(|state| state.handoff)
}

pub fn with_cancel_note(message: &str, cancelled: bool, clause: bool, exits_afterward: bool) -> String {
    handoff_done();
    if !cancelled {
        return message.to_string();
    }
    if clause {
        return format!("{message} \u{2014} {CANCELLED_CLAUSE}");
    }
    format!("{message}\n{}", if exits_afterward { CANCELLED_ON_EXIT } else { CANCELLED_SENTENCE })
}

pub fn carry_cancel_note(message: &str, previous: &str) -> String {
    if previous.contains(CANCELLED_CLAUSE) || previous.contains(CANCELLED_SENTENCE) || previous.contains(CANCELLED_ON_EXIT) {
        format!("{message} {CANCELLED_SENTENCE}")
    } else {
        message.to_string()
    }
}

static AUTO_CONTINUE: Mutex<bool> = Mutex::new(false);

pub fn queue_auto_continue() {
    *AUTO_CONTINUE.lock().unwrap_or_else(|error| error.into_inner()) = true;
}

pub fn take_auto_continue() -> Option<&'static str> {
    let mut queued = AUTO_CONTINUE.lock().unwrap_or_else(|error| error.into_inner());
    std::mem::take(&mut *queued).then_some(crate::usage_limits::limit_ui::AUTO_CONTINUE_PROMPT)
}

pub fn is_continuation_prompt(text: &str, model: &str) -> bool {
    text == RESUME_PROMPT || text == EARLY_PROMPT || active() && text.trim() == resume_text(model).trim()
}

#[cfg(test)]
mod tests {
    use super::blocks_main_model;

    #[test]
    fn a_limit_on_either_family_of_a_plan_setting_blocks_the_session() {
        let blocking = |model: &str| -> Vec<&str> {
            ["seven_day_opus", "seven_day_sonnet", "seven_day_overage_included"].into_iter().filter(|window| blocks_main_model(Some(window), model)).collect()
        };
        assert_eq!(blocking("opusplan"), ["seven_day_opus", "seven_day_sonnet"]);
        assert_eq!(blocking("fableplan"), ["seven_day_opus", "seven_day_overage_included"]);
        assert_eq!(blocking("fablesonnet[1m]"), ["seven_day_sonnet", "seven_day_overage_included"]);
        assert_eq!(blocking("sonnet"), ["seven_day_sonnet"]);
    }
}
