use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use crate::goal::ActiveGoal;

const DEFAULT_MINUTES: i64 = 30;
const FLOOR_MS: u64 = 60_000;
const DOUBLINGS: u64 = 2;
const IDLE_CAP: u64 = 3;
const LINE_WIDTH: usize = 120;
const MAX_TIMER_MS: u64 = 2_147_483_647;
pub const QUOTE_OPEN: &str = "Goal check-in: \u{ab}";
const SUMMARY_SUFFIX: &str = " \u{b7} idle check-ins paused until your next message";
const BODY_SUFFIX: &str = " Claude Code won't wake this session for another check-in until the user sends a message, so say clearly where things stand.";

pub fn interval_ms() -> u64 {
    if !crate::flags::on("tengu_saffron_wren") {
        return 0;
    }
    let minutes = crate::env_registry::env_int("CLAUDE_CODE_GOAL_CHECKIN_MINUTES").unwrap_or(DEFAULT_MINUTES);
    (minutes.max(0) as u64) * 60_000
}

pub fn reprompt_enabled() -> bool {
    crate::flags::on("tengu_pewter_avocet") && interval_ms() != 0
}

pub fn backoff_ms(interval: u64, count: u64) -> u64 {
    interval.saturating_mul(1 << count.min(DOUBLINGS))
}

#[derive(Clone, Debug, PartialEq)]
pub struct TaskView {
    pub id: String,
    pub label: String,
    pub text: String,
    pub started_ms: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Text {
    pub summary: String,
    pub body: String,
}

fn plain(text: &str) -> String {
    crate::memory_text::lookalikes_to_plain(text)
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

pub fn quoted(condition: &str) -> String {
    format!("{QUOTE_OPEN}{}\u{bb}", xml_escape(&plain(condition)))
}

fn cap(text: &str, max: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() <= max {
        return text.to_string();
    }
    let mut kept = String::from_utf16_lossy(&units[..max]);
    if kept.ends_with('\u{fffd}') && !text.contains('\u{fffd}') {
        kept.pop();
    }
    let rest = units.len() - kept.encode_utf16().count();
    format!("{kept}\u{2026} [+{rest} chars]")
}

pub fn text(condition: &str, deferred_ms: u64, tasks: &[TaskView]) -> Text {
    let minutes = ((deferred_ms as f64 / 60_000.0).round() as u64).max(1);
    let goal = quoted(condition);
    if tasks.is_empty() {
        return Text {
            summary: "Goal check-in: background work no longer running".into(),
            body: format!(
                "{goal} is still active. Its evaluation was deferred for {minutes} min while background work ran, and that work is no longer running (it finished or was stopped without reporting back). Continue toward the goal."
            ),
        };
    }
    let lines: Vec<String> = tasks
        .iter()
        .map(|task| xml_escape(&cap(&format!("- {} \u{b7} {} \u{b7} {}", task.id, task.label, plain(&task.text)), LINE_WIDTH)))
        .collect();
    Text {
        summary: "Goal check-in: background work still running".into(),
        body: format!(
            "{goal} is still active, and evaluation has been deferred for {minutes} min because background work is still running:\n{}\nCheck on their progress (e.g. read their output). If they are progressing, say so briefly and keep waiting; if they are stuck or no longer needed, fix or stop them and continue toward the goal.",
            lines.join("\n")
        ),
    }
}

pub fn with_idle_cap_notice(text: Text) -> Text {
    Text { summary: format!("{}{SUMMARY_SUFFIX}", text.summary), body: format!("{}{BODY_SUFFIX}", text.body) }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Clock {
    pub goal_set_at: u64,
    pub deferred_since: Option<u64>,
    pub checkin_count: u64,
    pub last_pass_at: Option<u64>,
    pub idle_count: u64,
    pub fire_at: Option<u64>,
}

fn capped(clock: &Clock) -> bool {
    clock.idle_count >= IDLE_CAP
}

fn pass(clock: &Clock, tasks: &[TaskView], now: u64, interval: u64) -> (u64, u64, bool) {
    let Some(since) = clock.deferred_since else { return (now, 0, true) };
    let earliest = tasks.iter().map(|task| task.started_ms).min();
    let new_run = match (clock.last_pass_at, earliest) {
        (Some(last), Some(earliest)) => earliest > last && now.saturating_sub(last) > interval,
        _ => false,
    };
    if new_run { (now, 0, true) } else { (since, clock.checkin_count, false) }
}

pub fn plan_turn_end(clock: &Clock, condition: &str, tasks: &[TaskView], now: u64) -> (Clock, Option<String>) {
    let interval = interval_ms();
    if interval == 0 {
        return (clock.clone(), None);
    }
    let (since, count, _) = pass(clock, tasks, now, interval);
    let elapsed = now.saturating_sub(since);
    if elapsed < backoff_ms(interval, count) {
        return (Clock { deferred_since: Some(since), checkin_count: count, last_pass_at: Some(now), ..clock.clone() }, None);
    }
    let next = Clock { deferred_since: Some(now), checkin_count: count + 1, last_pass_at: Some(now), ..clock.clone() };
    (next, Some(text(condition, elapsed, tasks).body))
}

pub fn arm(clock: &mut Clock, now: u64) {
    clock.fire_at = None;
    let interval = interval_ms();
    let Some(since) = clock.deferred_since else { return };
    if interval == 0 {
        return;
    }
    let wanted = backoff_ms(interval, clock.checkin_count);
    let spent = if capped(clock) { 0 } else { now.saturating_sub(since) };
    let delay = MAX_TIMER_MS.min(FLOOR_MS.max(wanted.saturating_sub(spent)));
    clock.fire_at = Some(now.saturating_add(delay));
}

#[derive(Debug, PartialEq)]
pub enum Fired {
    Quiet,
    Deliver(Text),
}

pub fn fire(clock: &mut Clock, condition: &str, tasks: &[TaskView], now: u64, busy: bool, notification_queued: bool) -> Fired {
    clock.fire_at = None;
    let interval = interval_ms();
    if interval == 0 || clock.deferred_since.is_none() {
        return Fired::Quiet;
    }
    if capped(clock) {
        arm(clock, now);
        return Fired::Quiet;
    }
    if busy || (tasks.is_empty() && notification_queued) {
        clock.fire_at = Some(now.saturating_add(FLOOR_MS));
        return Fired::Quiet;
    }
    let (since, count, new_run) = pass(clock, tasks, now, interval);
    if new_run {
        clock.deferred_since = Some(now);
        clock.checkin_count = 0;
        clock.last_pass_at = Some(now);
        arm(clock, now);
        return Fired::Quiet;
    }
    let elapsed = now.saturating_sub(since);
    clock.deferred_since = Some(now);
    clock.checkin_count = count + 1;
    clock.last_pass_at = Some(now);
    clock.idle_count += 1;
    let mut said = text(condition, elapsed, tasks);
    if capped(clock) {
        said = with_idle_cap_notice(said);
    }
    arm(clock, now);
    Fired::Deliver(said)
}

static CLOCK: LazyLock<Mutex<Option<Clock>>> = LazyLock::new(|| Mutex::new(None));
static STARTED: LazyLock<Mutex<HashMap<String, u64>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
static DETAILS: LazyLock<Mutex<HashMap<String, (bool, Option<String>)>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

use crate::util::now_ms;

pub fn note_task_started(task_id: &str) {
    if let Ok(mut started) = STARTED.lock() {
        started.insert(task_id.to_string(), now_ms());
    }
}

pub fn note_command(task_id: &str, command: &str) {
    if let Ok(mut details) = DETAILS.lock() {
        details.insert(task_id.to_string(), (false, Some(command.to_string())));
    }
}

pub fn note_monitor(task_id: &str) {
    if let Ok(mut details) = DETAILS.lock() {
        details.insert(task_id.to_string(), (true, None));
    }
}

pub fn running_tasks(rt: &crate::tools::Runtime) -> Vec<TaskView> {
    let started = STARTED.lock().map(|map| map.clone()).unwrap_or_default();
    let details = DETAILS.lock().map(|map| map.clone()).unwrap_or_default();
    rt.running_tasks()
        .into_iter()
        .filter(|task| matches!(task.task_type.as_str(), "local_agent" | "local_bash"))
        .filter(|task| !rt.observers.is_observer_agent(Some(&task.task_id)))
        .map(|task| {
            let (monitor, command) = details.get(&task.task_id).cloned().unwrap_or((false, None));
            let (label, text) = match task.task_type.as_str() {
                "local_agent" => ("subagent".to_string(), task.description.clone()),
                _ if monitor => ("monitor".to_string(), task.description.clone()),
                _ => ("shell".to_string(), command.unwrap_or_else(|| task.description.clone())),
            };
            TaskView { started_ms: started.get(&task.task_id).copied().unwrap_or_else(now_ms), id: task.task_id, label, text }
        })
        .collect()
}

fn clock_for(goal: &ActiveGoal) -> Clock {
    let mut slot = CLOCK.lock().unwrap_or_else(|error| error.into_inner());
    match slot.as_ref() {
        Some(clock) if clock.goal_set_at == goal.set_at => clock.clone(),
        _ => {
            let clock = Clock { goal_set_at: goal.set_at, ..Clock::default() };
            *slot = Some(clock.clone());
            clock
        }
    }
}

fn store(clock: Clock) {
    *CLOCK.lock().unwrap_or_else(|error| error.into_inner()) = Some(clock);
}

pub fn on_turn_end(rt: &crate::tools::Runtime, deferred: bool) -> Option<String> {
    let goal = crate::goal::active()?;
    let mut clock = clock_for(&goal);
    clock.fire_at = None;
    if !deferred {
        clock.deferred_since = None;
        clock.checkin_count = 0;
        clock.last_pass_at = None;
        store(clock);
        return None;
    }
    let tasks = running_tasks(rt);
    let now = now_ms();
    let (mut next, body) = plan_turn_end(&clock, &goal.condition, &tasks, now);
    if crate::transcript::interactive() {
        arm(&mut next, now);
    }
    store(next);
    if body.is_some() {
        let deferred = now.saturating_sub(clock.deferred_since.unwrap_or(now));
        crate::skills::debug_log_line(&format!("[goal] check-in injected (turn_end) after {}s deferred", (deferred as f64 / 1000.0).round() as u64));
    }
    body
}

pub fn next_fire_ms() -> Option<u64> {
    let goal = crate::goal::active()?;
    let slot = CLOCK.lock().unwrap_or_else(|error| error.into_inner());
    slot.as_ref().filter(|clock| clock.goal_set_at == goal.set_at).and_then(|clock| clock.fire_at)
}

pub fn due(rt: &crate::tools::Runtime, now: u64, busy: bool, notification_queued: bool) -> Option<String> {
    let goal = crate::goal::active()?;
    let mut clock = clock_for(&goal);
    if clock.fire_at.is_none_or(|at| now < at) {
        return None;
    }
    let tasks = running_tasks(rt);
    let fired = fire(&mut clock, &goal.condition, &tasks, now, busy, notification_queued);
    store(clock);
    match fired {
        Fired::Quiet => None,
        Fired::Deliver(said) => {
            crate::skills::debug_log_line("[goal] check-in injected (idle_timer)");
            Some(said.body)
        }
    }
}

pub fn on_user_prompt() {
    if let Ok(mut slot) = CLOCK.lock() {
        if let Some(clock) = slot.as_mut() {
            clock.idle_count = 0;
            clock.fire_at = None;
        }
    }
}

pub fn reset() {
    *CLOCK.lock().unwrap_or_else(|error| error.into_inner()) = None;
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: u64 = 60_000;

    fn task(id: &str, started: u64) -> TaskView {
        TaskView { id: id.into(), label: "shell".into(), text: "sleep 900".into(), started_ms: started }
    }

    fn with_minutes<T>(minutes: &str, body: impl FnOnce() -> T) -> T {
        static LOCK: Mutex<()> = Mutex::new(());
        let _guard = LOCK.lock().unwrap_or_else(|error| error.into_inner());
        crate::runtime_env::set_var("CLAUDE_CODE_GOAL_CHECKIN_MINUTES", minutes);
        let out = body();
        crate::runtime_env::remove_var("CLAUDE_CODE_GOAL_CHECKIN_MINUTES");
        out
    }

    #[test]
    fn the_wait_doubles_twice_then_holds() {
        assert_eq!(
            (0..5).map(|count| backoff_ms(30 * MIN, count)).collect::<Vec<_>>(),
            [30 * MIN, 60 * MIN, 120 * MIN, 120 * MIN, 120 * MIN]
        );
    }

    #[test]
    fn a_turn_end_before_the_interval_only_starts_the_clock() {
        with_minutes("10", || {
            let (clock, body) = plan_turn_end(&Clock::default(), "tests pass", &[task("b1", 1_000)], 1_000);
            assert_eq!(body, None);
            assert_eq!(clock.deferred_since, Some(1_000));
            assert_eq!(clock.checkin_count, 0);
            let (clock, body) = plan_turn_end(&clock, "tests pass", &[task("b1", 1_000)], 1_000 + 9 * MIN);
            assert_eq!((body, clock.last_pass_at), (None, Some(1_000 + 9 * MIN)));
            let (clock, body) = plan_turn_end(&clock, "tests pass", &[task("b1", 1_000)], 1_000 + 10 * MIN);
            let body = body.expect("due");
            assert!(body.starts_with("Goal check-in: \u{ab}tests pass\u{bb} is still active, and evaluation has been deferred for 10 min because background work is still running:\n- b1 \u{b7} shell \u{b7} sleep 900\n"));
            assert_eq!((clock.deferred_since, clock.checkin_count), (Some(1_000 + 10 * MIN), 1));
        });
    }

    #[test]
    fn a_task_started_after_a_long_gap_begins_a_new_run() {
        with_minutes("10", || {
            let clock = Clock { deferred_since: Some(0), checkin_count: 2, last_pass_at: Some(5 * MIN), ..Clock::default() };
            let (next, body) = plan_turn_end(&clock, "g", &[task("b2", 30 * MIN)], 30 * MIN + 5);
            assert_eq!(body, None);
            assert_eq!((next.deferred_since, next.checkin_count), (Some(30 * MIN + 5), 0));
        });
    }

    #[test]
    fn the_idle_timer_waits_the_backoff_less_what_was_spent_and_never_under_a_minute() {
        with_minutes("10", || {
            let mut clock = Clock { deferred_since: Some(1_000), ..Clock::default() };
            arm(&mut clock, 1_000 + 4 * MIN);
            assert_eq!(clock.fire_at, Some(1_000 + 10 * MIN));
            let mut clock = Clock { deferred_since: Some(0), ..Clock::default() };
            arm(&mut clock, 10 * MIN - 5);
            assert_eq!(clock.fire_at, Some(10 * MIN - 5 + MIN));
            let mut clock = Clock { deferred_since: Some(0), idle_count: 3, checkin_count: 3, ..Clock::default() };
            arm(&mut clock, 99);
            assert_eq!(clock.fire_at, Some(99 + 40 * MIN));
        });
    }

    #[test]
    fn the_idle_timer_checks_in_then_says_when_the_last_one_went() {
        with_minutes("10", || {
            let tasks = [task("b1", 0)];
            let mut clock = Clock { deferred_since: Some(0), fire_at: Some(10 * MIN), last_pass_at: Some(0), idle_count: 1, ..Clock::default() };
            let Fired::Deliver(first) = fire(&mut clock, "g", &tasks, 10 * MIN, false, false) else { panic!("quiet") };
            assert!(!first.body.contains("until the user sends a message"));
            assert_eq!((clock.idle_count, clock.checkin_count, clock.deferred_since), (2, 1, Some(10 * MIN)));
            assert_eq!(clock.fire_at, Some(30 * MIN));
            let Fired::Deliver(last) = fire(&mut clock, "g", &tasks, 30 * MIN, false, false) else { panic!("quiet") };
            assert!(last.body.ends_with("so say clearly where things stand."));
            assert!(last.summary.ends_with("idle check-ins paused until your next message"));
            assert_eq!(clock.idle_count, 3);
            assert_eq!(fire(&mut clock, "g", &tasks, 31 * MIN, false, false), Fired::Quiet);
            assert_eq!(clock.idle_count, 3);
        });
    }

    #[test]
    fn a_busy_session_is_asked_again_in_a_minute() {
        with_minutes("10", || {
            let mut clock = Clock { deferred_since: Some(0), fire_at: Some(10 * MIN), ..Clock::default() };
            assert_eq!(fire(&mut clock, "g", &[task("b1", 0)], 10 * MIN, true, false), Fired::Quiet);
            assert_eq!((clock.fire_at, clock.idle_count), (Some(11 * MIN), 0));
        });
    }

    #[test]
    fn work_that_ended_without_reporting_is_named() {
        let said = text("a < b", 20 * MIN + 31_000, &[]);
        assert_eq!(said.summary, "Goal check-in: background work no longer running");
        assert_eq!(
            said.body,
            "Goal check-in: \u{ab}a &lt; b\u{bb} is still active. Its evaluation was deferred for 21 min while background work ran, and that work is no longer running (it finished or was stopped without reporting back). Continue toward the goal."
        );
    }

    #[test]
    fn a_long_task_line_is_cut_with_a_count() {
        let long = TaskView { id: "x".into(), label: "monitor".into(), text: "a".repeat(200), started_ms: 0 };
        let body = text("g", MIN, &[long]).body;
        let line = body.lines().nth(1).unwrap();
        assert!(line.starts_with("- x \u{b7} monitor \u{b7} aaaa"));
        assert!(line.ends_with("\u{2026} [+96 chars]"), "{line}");
    }

    #[test]
    fn zero_minutes_turns_check_ins_off() {
        with_minutes("0", || {
            assert_eq!(interval_ms(), 0);
            assert!(!reprompt_enabled());
            let (clock, body) = plan_turn_end(&Clock::default(), "g", &[task("b", 0)], 99 * MIN);
            assert_eq!((clock, body), (Clock::default(), None));
        });
    }
}
