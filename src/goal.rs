use serde_json::{json, Value};

use crate::hooks::Verdict;
use crate::hook_kinds::Judgement;
use crate::tools::Runtime;

pub const MAX_CONDITION: usize = 4000;

const CLEAR_WORDS: [&str; 6] = ["clear", "stop", "off", "reset", "none", "cancel"];

const TRUST_GATE: &str = "/goal is only available in trusted workspaces. Restart, accept the trust dialog, and try again.";
const HOOKS_GATE: &str = "/goal can't run while hooks are restricted (disableAllHooks or allowManagedHooksOnly is set in settings or by policy).";

#[derive(Debug, Clone, PartialEq)]
pub struct ActiveGoal {
    pub condition: String,
    pub iterations: u64,
    pub set_at: u64,
    pub origin: &'static str,
    pub tokens_at_start: u64,
    pub last_reason: Option<String>,
}

static ACTIVE: parking_lot::Mutex<Option<ActiveGoal>> = parking_lot::const_mutex(None);

static STANDING: parking_lot::Mutex<Option<String>> = parking_lot::const_mutex(None);

pub const RETRY_DELAYS_MS: [u64; 3] = [60_000, 300_000, 900_000];
pub const RETRIES: usize = RETRY_DELAYS_MS.len();
pub const GOAL_CHECK_CAUSE: &str = "the goal check could not complete";

#[derive(Clone, Debug, PartialEq)]
pub struct Notice {
    pub level: &'static str,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq)]
struct Streak {
    goal_set_at: u64,
    retries: usize,
    gave_up: bool,
    due_ms: Option<u64>,
}

static STREAK: parking_lot::Mutex<Option<Streak>> = parking_lot::const_mutex(None);

pub fn retry_delay_ms(attempt: usize) -> u64 {
    RETRY_DELAYS_MS[attempt.min(RETRIES - 1)]
}

pub fn retry_notice(attempt: usize) -> String {
    let minutes = retry_delay_ms(attempt) / 60_000;
    format!(
        "Goal still active \u{b7} {GOAL_CHECK_CAUSE} \u{b7} retrying in {minutes} min ({}/{RETRIES}) \u{b7} send a message to retry now",
        attempt + 1
    )
}

pub fn gave_up_notice() -> String {
    format!("Goal paused after {RETRIES} automatic retries \u{b7} {GOAL_CHECK_CAUSE} \u{b7} send a message to continue")
}

pub fn check_in_body(condition: &str) -> String {
    format!(
        "{} is still active. The last turn ended before the goal could be evaluated: {GOAL_CHECK_CAUSE}. Continue toward the goal.",
        crate::goal_checkin::quoted(condition)
    )
}

fn clear_interruption() {
    *STREAK.lock() = None;
}

fn interruption(prompt: &str, now: u64) -> Option<Notice> {
    let active = ACTIVE.lock();
    let goal = active.as_ref().filter(|goal| goal.condition == prompt)?;
    let mut guard = STREAK.lock();
    let mut streak = match guard.as_ref() {
        Some(streak) if streak.goal_set_at == goal.set_at => streak.clone(),
        _ => Streak { goal_set_at: goal.set_at, retries: 0, gave_up: false, due_ms: None },
    };
    if streak.gave_up {
        return None;
    }
    if streak.retries >= RETRIES {
        streak.gave_up = true;
        streak.due_ms = None;
        *guard = Some(streak);
        return Some(Notice { level: "warning", text: gave_up_notice() });
    }
    let attempt = streak.retries;
    streak.retries += 1;
    streak.due_ms = Some(now.saturating_add(retry_delay_ms(attempt)));
    *guard = Some(streak);
    Some(Notice { level: "notice", text: retry_notice(attempt) })
}

pub fn next_check_in_ms() -> Option<u64> {
    let active = ACTIVE.lock();
    let goal = active.as_ref()?;
    STREAK.lock().as_ref().filter(|streak| streak.goal_set_at == goal.set_at && !streak.gave_up).and_then(|streak| streak.due_ms)
}

pub fn due_check_in(now: u64) -> Option<String> {
    let active = ACTIVE.lock();
    let goal = active.as_ref()?;
    let mut guard = STREAK.lock();
    let (due, stale) = match guard.as_ref() {
        Some(streak) if streak.goal_set_at == goal.set_at && !streak.gave_up => (streak.due_ms, false),
        Some(_) => (None, true),
        None => (None, false),
    };
    if stale {
        *guard = None;
        return None;
    }
    let due = due?;
    if now < due {
        return None;
    }
    if let Some(streak) = guard.as_mut() {
        streak.due_ms = None;
    }
    Some(check_in_body(&goal.condition))
}

pub fn active() -> Option<ActiveGoal> {
    ACTIVE.lock().clone()
}

pub fn compaction_marker() -> Option<Value> {
    if let Some(goal) = active() {
        return Some(sentinel(false, &goal.condition));
    }
    let standing = STANDING.lock().take()?;
    Some(sentinel(true, &standing))
}

use crate::util::now_ms;

pub fn output_tokens(rt: &Runtime) -> u64 {
    rt.session_usage.lock().map_or(0, |usage| usage.values().map(|model| model.output_tokens).sum())
}

pub fn meta_prompt(condition: &str) -> String {
    format!(
        "A session-scoped Stop hook is now active with condition: \"{condition}\". Briefly acknowledge the goal, then immediately start (or continue) working toward it \u{2014} treat the condition itself as your directive and do not pause to ask the user what to do. The hook will block stopping until the condition holds. It auto-clears once the condition is met \u{2014} do not tell the user to run `/goal clear` after success; that's only for clearing a goal early."
    )
}

pub fn sentinel(met: bool, condition: &str) -> Value {
    json!({"type": "goal_status", "met": met, "sentinel": true, "condition": condition})
}

pub fn desktop_own_session() -> bool {
    matches!(crate::runtime_env::var("CLAUDE_CODE_ENTRYPOINT").as_deref(), Ok("claude-desktop" | "claude-desktop-3p"))
        && !crate::env_registry::env_bool("CLAUDE_CODE_CHILD_SESSION")
        && !crate::env_registry::env_bool("CLAUDECODE")
}

pub fn settle_foreign(row: &Value, attachment: &Value, keep: Option<&str>) -> Value {
    let foreign = row.get("sessionId").is_some_and(|id| keep.is_none_or(|keep| id.as_str() != Some(keep)));
    let unmet = attachment.get("type").and_then(Value::as_str) == Some("goal_status")
        && attachment.get("met") != Some(&Value::Bool(true));
    if foreign && unmet {
        sentinel(true, attachment.get("condition").and_then(Value::as_str).unwrap_or_default())
    } else {
        attachment.clone()
    }
}

pub fn is_clear_word(arg: &str) -> bool {
    CLEAR_WORDS.contains(&arg.to_lowercase().as_str())
}

pub fn condition_len(condition: &str) -> usize {
    condition.encode_utf16().count()
}

fn refusal(rt: &Runtime) -> Option<&'static str> {
    if rt.hooks.hooks_restricted() {
        return Some(HOOKS_GATE);
    }
    if rt.interactive && !rt.hooks.workspace_trusted() {
        return Some(TRUST_GATE);
    }
    None
}

pub fn set(rt: &Runtime, condition: &str) -> Result<Value, &'static str> {
    if let Some(message) = refusal(rt) {
        return Err(message);
    }
    for prompt in crate::hooks::session_stop_prompts() {
        crate::hooks::remove_session_stop_prompt(&prompt);
    }
    crate::hooks::add_session_stop_prompt(condition);
    *ACTIVE.lock() = Some(ActiveGoal {
        condition: condition.to_string(),
        iterations: 0,
        set_at: now_ms(),
        origin: "user",
        tokens_at_start: output_tokens(rt),
        last_reason: None,
    });
    *STANDING.lock() = Some(condition.to_string());
    clear_interruption();
    crate::bridge::repl::publish_goal();
    Ok(sentinel(false, condition))
}

pub fn clear() -> Option<(String, Value)> {
    // A deferred check temporarily removes the hook, not the goal.
    let mut active = ACTIVE.lock();
    let prompts = crate::hooks::session_stop_prompts();
    let first = active.take().map(|goal| goal.condition).or_else(|| prompts.first().cloned())?;
    for prompt in &prompts {
        crate::hooks::remove_session_stop_prompt(prompt);
    }
    drop(active);
    *STANDING.lock() = None;
    clear_interruption();
    crate::bridge::repl::publish_goal();
    let marker = sentinel(true, &first);
    Some((first, marker))
}

pub fn reset() {
    for prompt in crate::hooks::session_stop_prompts() {
        crate::hooks::remove_session_stop_prompt(&prompt);
    }
    *ACTIVE.lock() = None;
    *STANDING.lock() = None;
    clear_interruption();
    crate::goal_checkin::reset();
}

pub fn user_prompted() {
    clear_interruption();
    crate::goal_checkin::on_user_prompt();
}

fn turns(count: u64) -> String {
    format!("{count} {}", if count == 1 { "turn" } else { "turns" })
}

pub fn first_line(text: &str) -> &str {
    text.split('\n').next().unwrap_or_default()
}

fn active_text(goal: &ActiveGoal) -> String {
    let progress = if goal.iterations == 0 { "not yet evaluated".to_string() } else { turns(goal.iterations) };
    let last = goal.last_reason.as_deref().map_or_else(String::new, |reason| format!("\nLast check: {}", first_line(reason.trim())));
    format!("Goal active: {} ({progress}){last}", goal.condition)
}

pub struct Reply {
    pub text: String,
    pub query: Option<String>,
    pub marker: Option<Value>,
}

pub const SET_PREFIX: &str = "Goal set: ";

pub fn answered_with_a_query(answer: &str) -> bool {
    answer.starts_with(SET_PREFIX)
}

impl Reply {
    fn text(text: impl Into<String>) -> Reply {
        Reply { text: text.into(), query: None, marker: None }
    }
}

fn run(rt: &Runtime, condition: &str) -> Reply {
    if is_clear_word(condition) {
        return match clear() {
            None => Reply::text("No goal set"),
            Some((cleared, marker)) => Reply { text: format!("Goal cleared: {cleared}"), query: None, marker: Some(marker) },
        };
    }
    let length = condition_len(condition);
    if length > MAX_CONDITION {
        return Reply::text(format!("Goal condition is limited to {MAX_CONDITION} characters (got {length})"));
    }
    match set(rt, condition) {
        Err(message) => Reply::text(message),
        Ok(marker) => Reply { text: format!("{SET_PREFIX}{condition}"), query: Some(meta_prompt(condition)), marker: Some(marker) },
    }
}

pub fn command(rt: &Runtime, args: &str) -> Reply {
    let condition = args.trim();
    if condition.is_empty() {
        return Reply::text(match active() {
            None => "No goal set. Usage: `/goal <condition>`".to_string(),
            Some(goal) => active_text(&goal),
        });
    }
    run(rt, condition)
}

pub fn interactive(rt: &Runtime, args: &str) -> Option<Reply> {
    let condition = args.trim();
    (!condition.is_empty()).then(|| run(rt, condition))
}

pub struct Achieved {
    pub condition: String,
    pub iterations: Option<u64>,
    pub duration_ms: Option<u64>,
    pub tokens: Option<u64>,
}

pub fn last_achieved<'a>(attachments: impl DoubleEndedIterator<Item = &'a Value>) -> Option<Achieved> {
    attachments.rev()
        .filter(|attachment| attachment.get("type").and_then(Value::as_str) == Some("goal_status"))
        .find(|attachment| attachment.get("met") == Some(&Value::Bool(true)) && attachment.get("sentinel") != Some(&Value::Bool(true)))
        .map(|attachment| Achieved {
            condition: attachment.get("condition").and_then(Value::as_str).unwrap_or_default().to_string(),
            iterations: attachment.get("iterations").and_then(Value::as_u64),
            duration_ms: attachment.get("durationMs").and_then(Value::as_u64),
            tokens: attachment.get("tokens").and_then(Value::as_u64),
        })
}

pub fn standing_condition<'a>(attachments: impl DoubleEndedIterator<Item = &'a Value>) -> Option<String> {
    let newest = attachments.rev().find(|attachment| attachment.get("type").and_then(Value::as_str) == Some("goal_status"))?;
    if newest.get("met") == Some(&Value::Bool(true)) || newest.get("failed") == Some(&Value::Bool(true)) {
        return None;
    }
    newest.get("condition").and_then(Value::as_str).filter(|condition| !condition.is_empty()).map(str::to_string)
}

pub fn restore<'a>(rt: &Runtime, attachments: impl DoubleEndedIterator<Item = &'a Value>) {
    let standing = standing_condition(attachments);
    let condition = standing.clone().filter(|_| refusal(rt).is_none());
    reset();
    *STANDING.lock() = standing;
    let Some(condition) = condition else { return };
    crate::hooks::add_session_stop_prompt(&condition);
    *ACTIVE.lock() = Some(ActiveGoal {
        condition,
        iterations: 0,
        set_at: now_ms(),
        origin: "restored",
        tokens_at_start: output_tokens(rt),
        last_reason: None,
    });
    clear_interruption();
}

pub struct Settled {
    pub status: Value,
    pub after_feedback: bool,
    pub blocking: Option<String>,
}

pub fn settle(rt: &Runtime, verdicts: &[Verdict]) -> (Vec<Settled>, Vec<Notice>) {
    let mut settled = Vec::new();
    let mut notices = Vec::new();
    for verdict in verdicts.iter().filter(|verdict| verdict.from_session) {
        let registered = crate::hooks::session_stop_prompts().iter().any(|prompt| *prompt == verdict.prompt);
        match &verdict.judgement {
            Judgement::Met { reason } | Judgement::Impossible { reason } if registered => {
                crate::hooks::remove_session_stop_prompt(&verdict.prompt);
                let mut active = ACTIVE.lock();
                let Some(goal) = active.as_ref().filter(|goal| goal.condition == verdict.prompt) else { continue };
                let iterations = goal.iterations + 1;
                let duration = now_ms().saturating_sub(goal.set_at);
                let tokens = output_tokens(rt).saturating_sub(goal.tokens_at_start);
                *active = None;
                *STANDING.lock() = None;
                clear_interruption();
                let failed = matches!(verdict.judgement, Judgement::Impossible { .. });
                let mut status = serde_json::Map::new();
                status.insert("type".into(), json!("goal_status"));
                status.insert("met".into(), json!(!failed));
                if failed {
                    status.insert("failed".into(), json!(true));
                }
                status.insert("condition".into(), json!(verdict.prompt));
                if let Some(reason) = reason {
                    status.insert("reason".into(), json!(reason));
                }
                status.insert("iterations".into(), json!(iterations));
                status.insert("durationMs".into(), json!(duration));
                status.insert("tokens".into(), json!(tokens));
                settled.push(Settled { status: Value::Object(status), after_feedback: false, blocking: None });
            }
            Judgement::Unmet { reason, .. } if registered => {
                let mut active = ACTIVE.lock();
                let Some(goal) = active.as_mut().filter(|goal| goal.condition == verdict.prompt) else { continue };
                goal.iterations += 1;
                goal.last_reason = reason.clone();
                clear_interruption();
                let mut status = serde_json::Map::new();
                status.insert("type".into(), json!("goal_status"));
                status.insert("met".into(), json!(false));
                status.insert("condition".into(), json!(verdict.prompt));
                if let Some(reason) = reason {
                    status.insert("reason".into(), json!(reason));
                }
                settled.push(Settled { status: Value::Object(status), after_feedback: true, blocking: verdict.blocking.clone() });
            }
            // The check itself errored (a malformed answer, a failed
            // request): the goal stays in force and a re-check is armed.
            Judgement::Failed { .. } if registered => {
                if !crate::goal_checkin::reprompt_enabled() || !crate::transcript::interactive() {
                    clear_interruption();
                } else if let Some(notice) = interruption(&verdict.prompt, now_ms()) {
                    notices.push(notice);
                }
            }
            _ => {}
        }
    }
    if !settled.is_empty() {
        crate::bridge::repl::publish_goal();
    }
    (settled, notices)
}

pub struct Deferral(String);

impl Drop for Deferral {
    fn drop(&mut self) {
        let active = ACTIVE.lock();
        if active.as_ref().is_some_and(|goal| goal.condition == self.0)
            && !crate::hooks::session_stop_prompts().contains(&self.0)
        {
            crate::hooks::add_session_stop_prompt(&self.0);
        }
    }
}

pub fn defer(rt: &Runtime) -> Option<Deferral> {
    let goal = active()?;
    let running = rt.tasks.lock().ok()?.running.iter().any(|task| matches!(task.task_type.as_str(), "local_agent" | "local_bash"));
    if !running || !crate::hooks::session_stop_prompts().iter().any(|prompt| *prompt == goal.condition) {
        return None;
    }
    crate::hooks::remove_session_stop_prompt(&goal.condition);
    crate::skills::debug_log_line("[goal] evaluation deferred \u{2014} background work still running");
    Some(Deferral(goal.condition))
}

pub fn compact_count(n: u64) -> String {
    let Some((div, unit)) = [(1_000_000_000_000u64, 't'), (1_000_000_000, 'b'), (1_000_000, 'm'), (1_000, 'k')]
        .into_iter()
        .find(|(div, _)| n >= *div)
    else {
        return n.to_string();
    };
    let tenths = (n as u128 * 10 + u128::from(div / 2)) / u128::from(div);
    format!("{}.{}{unit}", tenths / 10, tenths % 10).replacen(".0", "", 1)
}

pub fn most_significant(ms: u64) -> String {
    if ms < 60_000 {
        return if ms == 0 { "0s".to_string() } else { format!("{}s", ms / 1000) };
    }
    let mut days = ms / 86_400_000;
    let mut hours = ms % 86_400_000 / 3_600_000;
    let mut minutes = ms % 3_600_000 / 60_000;
    let seconds = (ms % 60_000 + 500) / 1000;
    if seconds == 60 {
        minutes += 1;
    }
    if minutes == 60 {
        minutes = 0;
        hours += 1;
    }
    if hours == 24 {
        hours = 0;
        days += 1;
    }
    if days > 0 {
        format!("{days}d")
    } else if hours > 0 {
        format!("{hours}h")
    } else if minutes > 0 {
        format!("{minutes}m")
    } else {
        format!("{}s", seconds % 60)
    }
}

pub fn run_parts(duration_ms: Option<u64>, iterations: Option<u64>, tokens: Option<u64>) -> Vec<String> {
    let mut parts = Vec::new();
    if let Some(duration) = duration_ms {
        parts.push(most_significant(duration));
    }
    if let Some(iterations) = iterations {
        parts.push(turns(iterations));
    }
    if let Some(tokens) = tokens {
        parts.push(format!("{} tokens", compact_count(tokens)));
    }
    parts
}

pub fn running_parts(rt: &Runtime, goal: &ActiveGoal) -> Vec<String> {
    let mut parts = vec![format!("running {}", most_significant(now_ms().saturating_sub(goal.set_at)))];
    if goal.iterations > 0 {
        parts.push(turns(goal.iterations));
    }
    parts.push(format!("{} tokens", compact_count(output_tokens(rt).saturating_sub(goal.tokens_at_start))));
    parts
}

pub fn elapsed_ms(goal: &ActiveGoal) -> u64 {
    now_ms().saturating_sub(goal.set_at)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn side_chat_settles_only_other_sessions_unmet_goals() {
        let unmet = json!({"type": "goal_status", "met": false, "condition": "ship it"});
        let met = json!({"type": "goal_status", "met": true, "condition": "done"});
        let own = json!({"sessionId": "source"});
        let other = json!({"sessionId": "earlier"});
        let settled = sentinel(true, "ship it");
        assert_eq!(settle_foreign(&own, &unmet, Some("source")), unmet);
        assert_eq!(settle_foreign(&other, &unmet, Some("source")), settled);
        assert_eq!(settle_foreign(&own, &unmet, None), settled);
        assert_eq!(settle_foreign(&json!({}), &unmet, None), unmet);
        assert_eq!(settle_foreign(&other, &met, None), met);
    }

    #[test]
    fn clear_words_ignore_case() {
        assert!(is_clear_word("Clear") && is_clear_word("CANCEL") && is_clear_word("none"));
        assert!(!is_clear_word("clear it"));
    }

    #[test]
    fn the_retry_streak_counts_its_attempts() {
        assert_eq!(RETRY_DELAYS_MS, [60_000, 300_000, 900_000]);
        assert_eq!(RETRIES, 3);
        assert_eq!(retry_delay_ms(0), 60_000);
        assert_eq!(retry_delay_ms(1), 300_000);
        assert_eq!(retry_delay_ms(2), 900_000);
        assert_eq!(retry_delay_ms(9), 900_000);
        for (attempt, minutes) in [(0, 1), (1, 5), (2, 15)] {
            assert_eq!(
                retry_notice(attempt),
                format!(
                    "Goal still active \u{b7} the goal check could not complete \u{b7} retrying in {minutes} min ({}/{RETRIES}) \u{b7} send a message to retry now",
                    attempt + 1
                ),
            );
        }
        assert_eq!(
            gave_up_notice(),
            "Goal paused after 3 automatic retries \u{b7} the goal check could not complete \u{b7} send a message to continue",
        );
        assert_eq!(
            check_in_body("tests pass"),
            "Goal check-in: \u{ab}tests pass\u{bb} is still active. The last turn ended before the goal could be evaluated: the goal check could not complete. Continue toward the goal.",
        );
    }

    #[test]
    fn clearing_a_deferred_goal_does_not_reinstall_its_stop_hook() {
        const CHILD: &str = "CLAUDE_TEST_DEFERRED_GOAL";
        if crate::runtime_env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "goal::tests::clearing_a_deferred_goal_does_not_reinstall_its_stop_hook"])
                .env(CHILD, "1").status().unwrap();
            assert!(status.success());
            return;
        }
        *ACTIVE.lock() = Some(ActiveGoal {
            condition: "ship it".into(), iterations: 0, set_at: 1, origin: "user", tokens_at_start: 0, last_reason: None,
        });
        let deferred = Deferral("ship it".into());
        assert_eq!(clear().unwrap().0, "ship it");
        drop(deferred);
        assert!(active().is_none());
        assert!(crate::hooks::session_stop_prompts().is_empty());
    }

    #[test]
    fn a_failed_check_arms_three_rechecks_then_pauses() {
        let goal = ActiveGoal { condition: "ship it".into(), iterations: 2, set_at: 1_000, origin: "user", tokens_at_start: 0, last_reason: None };
        *ACTIVE.lock() = Some(goal);
        clear_interruption();

        let first = interruption("ship it", 10_000).expect("the first check arms one");
        assert_eq!((first.level, first.text), ("notice", retry_notice(0)));
        assert_eq!(due_check_in(69_999), None);
        assert_eq!(due_check_in(70_000).as_deref(), Some(check_in_body("ship it").as_str()));
        assert_eq!(due_check_in(70_000), None);

        assert_eq!(interruption("ship it", 80_000).map(|notice| notice.text), Some(retry_notice(1)));
        assert_eq!(interruption("ship it", 90_000).map(|notice| notice.text), Some(retry_notice(2)));
        let paused = interruption("ship it", 100_000).expect("the fourth gives up");
        assert_eq!((paused.level, paused.text), ("warning", gave_up_notice()));
        assert_eq!(interruption("ship it", 200_000), None);
        assert_eq!(due_check_in(900_000), None);

        clear_interruption();
        assert!(interruption("ship it", 10_000).is_some());
        clear_interruption();
        assert!(interruption("ship it", 10_000).is_some());
        assert_eq!(interruption("something else", 10_000), None);
        *ACTIVE.lock() = None;
        clear_interruption();
    }

    #[test]
    fn standing_condition_reads_the_newest_marker() {
        let set = sentinel(false, "tests pass");
        let cleared = sentinel(true, "tests pass");
        let unmet = json!({"type": "goal_status", "met": false, "condition": "docs built", "reason": "no"});
        assert_eq!(standing_condition([&set].into_iter()), Some("tests pass".into()));
        assert_eq!(standing_condition([&set, &cleared].into_iter()), None);
        assert_eq!(standing_condition([&set, &unmet].into_iter()), Some("docs built".into()));
        let failed = json!({"type": "goal_status", "met": false, "failed": true, "condition": "x"});
        assert_eq!(standing_condition([&set, &failed].into_iter()), None);
    }

    #[test]
    fn last_achieved_skips_markers() {
        let met = json!({"type": "goal_status", "met": true, "condition": "a", "iterations": 2, "durationMs": 61000, "tokens": 1400});
        let cleared = sentinel(true, "b");
        let found = last_achieved([&met, &cleared].into_iter()).unwrap();
        assert_eq!(found.condition, "a");
        assert_eq!(run_parts(found.duration_ms, found.iterations, found.tokens), ["1m", "2 turns", "1.4k tokens"]);
    }

    #[test]
    fn active_text_names_the_last_check() {
        let mut goal = ActiveGoal {
            condition: "ship it".into(), iterations: 0, set_at: 0, origin: "user", tokens_at_start: 0, last_reason: None,
        };
        assert_eq!(active_text(&goal), "Goal active: ship it (not yet evaluated)");
        goal.iterations = 1;
        goal.last_reason = Some("  tests fail\nmore ".into());
        assert_eq!(active_text(&goal), "Goal active: ship it (1 turn)\nLast check: tests fail");
    }

    #[test]
    fn durations_keep_the_largest_unit() {
        assert_eq!(most_significant(0), "0s");
        assert_eq!(most_significant(59_400), "59s");
        assert_eq!(most_significant(3_599_999), "1h");
        assert_eq!(most_significant(90_061_000), "1d");
    }

    #[test]
    fn length_counts_utf16_units() {
        assert_eq!(condition_len("\u{1F600}"), 2);
    }
}
