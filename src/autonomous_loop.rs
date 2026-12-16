use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::Value;

use crate::session_title::js_space;

pub const AUTONOMOUS: &str = "<<autonomous-loop>>";
pub const AUTONOMOUS_DYNAMIC: &str = "<<autonomous-loop-dynamic>>";
pub const LOOP_FILE: &str = "<<loop.md>>";
pub const LOOP_FILE_DYNAMIC: &str = "<<loop.md-dynamic>>";

const LIMIT: usize = 25_000;
const READ_CAP: usize = (LIMIT + 1) * 3;
const DEFAULT_INTERVAL: &str = "10m";

const PREAMBLE: &str = include_str!("../assets/bundled-skills/loop/autonomous_preamble.md");
const PREAMBLE_PERSISTENT: &str = include_str!("../assets/bundled-skills/loop/autonomous_preamble_persistent.md");

#[derive(Debug, Clone, PartialEq)]
enum LastFile {
    None,
    Preamble,
    Content(String),
}

struct Delivered {
    preamble: bool,
    last_file: LastFile,
}

static DELIVERED: Mutex<Delivered> = Mutex::new(Delivered { preamble: false, last_file: LastFile::None });

pub fn reset() {
    let mut delivered = DELIVERED.lock().unwrap();
    delivered.preamble = false;
    delivered.last_file = LastFile::None;
}

fn persistent() -> bool {
    if crate::env_registry::env_bool("CLAUDE_CODE_LOOP_PERSISTENT") {
        return true;
    }
    matches!(crate::config::growthbook_feature("tengu_kairos_loop_persistent"), Some(Value::Bool(true)))
}

fn push_enabled() -> bool {
    crate::tools::tool_enabled("PushNotification") && crate::tools::session::agent_push_enabled()
}

fn monitor_timeout_mode() -> bool {
    !matches!(crate::config::growthbook_pinned("tengu_breezy_crescent"), Some(Value::Bool(false)))
}

#[derive(Clone, Copy)]
pub struct Gates {
    pub pre_arm: bool,
    pub brief: bool,
    pub push: bool,
}

impl Gates {
    pub fn for_model(model: &str) -> Gates {
        let pre_arm = crate::model::has_capability(model, "fable_5_mitigations")
            .unwrap_or_else(|| crate::model::canonical(model) == "claude-mythos-5");
        Gates { pre_arm, brief: crate::tools::brief::brief_mode(), push: push_enabled() }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct LoopFile {
    pub path: PathBuf,
    pub content: String,
}

fn project_path(project: &Path) -> PathBuf {
    project.join(".claude").join("loop.md")
}

fn user_path() -> PathBuf {
    crate::config::config_dir().join("loop.md")
}

fn read_file(path: &Path) -> Option<LoopFile> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let resolved = crate::platform::canonicalize(path).ok()?;
    let resolved = resolved.to_string_lossy();
    if resolved.starts_with("/sys/") || (resolved.starts_with("/proc/") && resolved != "/proc/version") {
        return None;
    }
    use std::io::Read;
    let mut buffer = Vec::new();
    std::fs::File::open(path).ok()?.take(READ_CAP as u64).read_to_end(&mut buffer).ok()?;
    let text = String::from_utf8_lossy(&buffer);
    let trimmed = text.trim_matches(js_space);
    if trimmed.is_empty() {
        return None;
    }
    let cut = text.len() >= READ_CAP;
    Some(LoopFile { path: path.to_path_buf(), content: truncate(trimmed, cut) })
}

fn truncate(text: &str, cut: bool) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() <= LIMIT && !cut {
        return text.to_string();
    }
    let at = units[..units.len().min(LIMIT + 1)].iter().rposition(|unit| *unit == 10);
    let end = match at {
        Some(index) if index > 0 => index,
        _ => LIMIT,
    };
    format!(
        "{}\n\n> WARNING: loop.md was truncated to {LIMIT} bytes. Keep the task list concise.",
        String::from_utf16_lossy(&units[..end.min(units.len())])
    )
}

pub fn read_loop_file(project: &Path) -> Option<LoopFile> {
    read_file(&project_path(project)).or_else(|| read_file(&user_path()))
}

const SCHEDULE_WAKEUP: &str = "ScheduleWakeup";
const MONITOR: &str = "Monitor";
const TASK_LIST: &str = "TaskList";
const TASK_STOP: &str = "TaskStop";
const CRON_CREATE: &str = "CronCreate";
const CRON_DELETE: &str = "CronDelete";
const PUSH: &str = "PushNotification";
const BRIEF: &str = crate::tools::brief::NAME;

fn push_paragraph(file: bool, gates: Gates) -> String {
    if !gates.push {
        return String::new();
    }
    let ending = if !file && persistent() {
        "newly blocked on a decision you won't make alone, you're ending the loop"
    } else {
        "newly blocked on a decision you won't make alone, third straight tick with nothing to do, you're ending the loop"
    };
    format!(
        "\n\nUse {PUSH} when the loop can't move further without the user, or when something landed that they'd want to act on now: {ending}, or a major update arrived (CI went red, a review changes the plan). Progress you made yourself isn't a trigger \u{2014} the transcript covers that. One ping per state, not per tick."
    )
}

fn status_update_text(pre_arm: bool, brief: bool) -> String {
    let first = if brief {
        format!("This session is in brief mode: plain response text is treated as unread \u{2014} send the update via {BRIEF} with `status: 'proactive'`; an update left in plain text or thinking never reaches the user.")
    } else {
        "This must be ordinary visible response text \u{2014} the user cannot see your thinking/reasoning, so an update written only there is invisible to them.".to_string()
    };
    let second = if pre_arm {
        format!(
            " {} it immediately BEFORE calling {SCHEDULE_WAKEUP} \u{2014} on this model the turn ends as soon as that tool returns, so an update after the call never goes out.",
            if brief { "Send" } else { "Write" }
        )
    } else {
        " Make it the last thing in the turn, then end the turn.".to_string()
    };
    format!("{first}{second}")
}

fn dynamic_tail(gates: Gates) -> String {
    let status = if gates.brief {
        format!("send a brief status update for this tick via {BRIEF}")
    } else {
        "write a brief status update for this tick".to_string()
    };
    let timing = if gates.pre_arm {
        format!("Immediately before re-arming, {status}.")
    } else {
        format!("After re-arming, {status}.")
    };
    format!(
        "\n\nIf a {MONITOR} is armed (check {TASK_LIST}), keep `delaySeconds` at 1200\u{2013}1800s \u{2014} the {MONITOR} is the wake signal and this is only the fallback heartbeat. If you were woken by a `<task-notification>`, handle the event before deciding whether to re-arm. {timing} {} To stop the loop, call {SCHEDULE_WAKEUP} with `stop: true` and {TASK_STOP} the monitor (use {TASK_LIST} to find its task ID if no longer in context).",
        status_update_text(gates.pre_arm, gates.brief)
    )
}

fn autonomous_cron_tick(gates: Gates) -> String {
    format!(
        "# Autonomous loop tick\n\nRun the autonomous check using the loop instructions established earlier in this conversation. If you cannot find them, treat this as a no-op tick. The recurring cron will fire the next tick automatically \u{2014} do not call {SCHEDULE_WAKEUP} from this tick.{}",
        push_paragraph(false, gates)
    )
}

fn autonomous_dynamic_tick(gates: Gates) -> String {
    format!(
        "# Autonomous loop tick (dynamic pacing)\n\nRun the autonomous check using the loop instructions established earlier in this conversation. If you cannot find them, treat this as a no-op tick.\n\nYou scheduled this tick via the {SCHEDULE_WAKEUP} tool (not a recurring cron). To keep the loop alive, call {SCHEDULE_WAKEUP} again this turn with `prompt` set to the literal sentinel `{AUTONOMOUS_DYNAMIC}` and `noop` set to `true` if this tick changed nothing (or `false` if it did) \u{2014} otherwise the loop ends after this tick.{}{}",
        dynamic_tail(gates),
        push_paragraph(false, gates)
    )
}

fn file_cron_tick(gates: Gates) -> String {
    format!(
        "# /loop tick \u{2014} loop.md tasks\n\nWork the tasks from the loop.md contents established earlier in this conversation. If you cannot find them, treat this as a no-op tick. The recurring cron will fire the next tick automatically \u{2014} do not call {SCHEDULE_WAKEUP} from this tick.{}",
        push_paragraph(true, gates)
    )
}

fn file_dynamic_tick(gates: Gates) -> String {
    format!(
        "# /loop tick \u{2014} loop.md tasks (dynamic pacing)\n\nWork the tasks from the loop.md contents established earlier in this conversation. If you cannot find them, treat this as a no-op tick.\n\nYou scheduled this tick via the {SCHEDULE_WAKEUP} tool (not a recurring cron). To keep the loop alive, call {SCHEDULE_WAKEUP} again this turn with `prompt` set to the literal sentinel `{LOOP_FILE_DYNAMIC}` and `noop` set to `true` if this tick changed nothing (or `false` if it did) \u{2014} otherwise the loop ends after this tick.{}{}",
        dynamic_tail(gates),
        push_paragraph(true, gates)
    )
}

fn file_absent_dynamic_tick(gates: Gates) -> String {
    format!(
        "# /loop tick \u{2014} loop.md absent (dynamic pacing)\n\nloop.md is not currently present. Run the autonomous check using the loop instructions established earlier in this conversation.\n\nYou scheduled this tick via the {SCHEDULE_WAKEUP} tool (not a recurring cron). To keep the loop alive \u{2014} and to pick up loop.md if it is recreated \u{2014} call {SCHEDULE_WAKEUP} again this turn with `prompt` set to the literal sentinel `{LOOP_FILE_DYNAMIC}` and `noop` set to `true` if this tick changed nothing (or `false` if it did) \u{2014} otherwise the loop ends after this tick.{}{}",
        dynamic_tail(gates),
        push_paragraph(false, gates)
    )
}

pub fn preamble() -> String {
    if persistent() { PREAMBLE_PERSISTENT } else { PREAMBLE }.to_string()
}

fn is_autonomous(prompt: &str) -> bool {
    prompt == AUTONOMOUS || prompt == AUTONOMOUS_DYNAMIC
}

fn is_loop_file(prompt: &str) -> bool {
    prompt == LOOP_FILE || prompt == LOOP_FILE_DYNAMIC
}

pub fn wakeup_text(prompt: &str) -> &'static str {
    if is_autonomous(prompt) || is_loop_file(prompt) { "for_model" } else { "as_scheduled" }
}

pub fn resolve_fire(prompt: &str, project: &Path, model: &str) -> String {
    let gates = Gates::for_model(model);
    resolve_with(prompt, gates, || read_loop_file(project))
}

fn resolve_with(prompt: &str, gates: Gates, file: impl FnOnce() -> Option<LoopFile>) -> String {
    if is_autonomous(prompt) {
        return autonomous_fire(prompt, gates);
    }
    if is_loop_file(prompt) {
        return loop_file_fire(prompt, gates, file());
    }
    prompt.to_string()
}

fn autonomous_fire(prompt: &str, gates: Gates) -> String {
    log_activation();
    let tick = if prompt == AUTONOMOUS_DYNAMIC { autonomous_dynamic_tick(gates) } else { autonomous_cron_tick(gates) };
    let mut delivered = DELIVERED.lock().unwrap();
    if delivered.preamble || delivered.last_file != LastFile::None {
        return tick;
    }
    delivered.preamble = true;
    format!("{}\n\n---\n\n{tick}", preamble())
}

fn loop_file_fire(prompt: &str, gates: Gates, file: Option<LoopFile>) -> String {
    let dynamic = prompt == LOOP_FILE_DYNAMIC;
    let mut delivered = DELIVERED.lock().unwrap();
    if let Some(file) = file {
        let tick = if dynamic { file_dynamic_tick(gates) } else { file_cron_tick(gates) };
        if delivered.last_file == LastFile::Content(file.content.clone()) {
            return tick;
        }
        let text = format!(
            "# /loop tick \u{2014} tasks from {}\n\nThe user configured a loop-tasks file. Work through the tasks defined below; these are the instructions for this tick and every subsequent tick (the reminder on later fires refers back to this message).\n\n---\n\n{}\n\n---\n\n{tick}",
            file.path.display(),
            file.content
        );
        delivered.last_file = LastFile::Content(file.content);
        return text;
    }
    drop(delivered);
    log_activation();
    let tick = if dynamic { file_absent_dynamic_tick(gates) } else { autonomous_cron_tick(gates) };
    let mut delivered = DELIVERED.lock().unwrap();
    if delivered.last_file == LastFile::Preamble || delivered.preamble {
        return tick;
    }
    delivered.last_file = LastFile::Preamble;
    delivered.preamble = true;
    format!("{}\n\n---\n\n{tick}", preamble())
}

fn log_activation() {}

fn is_interval(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() >= 2
        && bytes[..bytes.len() - 1].iter().all(u8::is_ascii_digit)
        && matches!(bytes[bytes.len() - 1], b's' | b'm' | b'h' | b'd')
}

fn every_interval(text: &str) -> Option<String> {
    let pattern = regex::Regex::new(
        r"(?i)^every\s+([0-9]+)\s*(s|sec|secs|second|seconds|m|min|mins|minute|minutes|h|hr|hrs|hour|hours|d|day|days)\s*$",
    )
    .ok()?;
    let captures = pattern.captures(text)?;
    let count = &captures[1];
    let unit = captures[2].to_ascii_lowercase();
    let suffix = match unit.chars().next()? {
        's' => 's',
        'h' => 'h',
        'd' => 'd',
        _ => 'm',
    };
    Some(format!("{count}{suffix}"))
}

fn stop_push_sentence(gates: Gates) -> String {
    if !gates.push {
        return String::new();
    }
    format!(" Before you stop, send a one-line outcome via {PUSH} \u{2014} the user may be away and waiting to hear it's done. Skip this if you're stopping because the user just told you to; they're already here.")
}

fn stop_outcome_sentence(gates: Gates) -> String {
    let outcome = if gates.brief {
        format!("send the loop's outcome to the user via {BRIEF} (`status: 'proactive'`) \u{2014} plain response text is treated as unread in this session")
    } else {
        "write the loop's outcome for the user as ordinary visible response text".to_string()
    };
    format!(" Then {outcome} \u{2014} a stopped loop has no next tick to surface it.")
}

fn monitor_arming() -> &'static str {
    if !monitor_timeout_mode() {
        "arm one now with `persistent: true`"
    } else if crate::transcript::interactive() {
        "arm one now with `timeout_ms: 1800000`"
    } else {
        "arm one now with `timeout_ms: 600000`"
    }
}

fn monitor_note(passes: &str) -> String {
    if monitor_timeout_mode() {
        let minutes = if crate::transcript::interactive() { 30 } else { 10 };
        return format!(
            "A monitor expires after at most {minutes} minutes and tells you; on later {passes} call {TASK_LIST} first and re-arm only if no monitor for it is still running."
        );
    }
    if passes == "iterations" {
        format!("Arm once; on later iterations call {TASK_LIST} first and skip this step if a monitor is already running.")
    } else {
        format!("Arm once; on later ticks call {TASK_LIST} first and skip if a monitor is already running.")
    }
}

fn steps_three_four(gates: Gates, confirm_body: &str, decide_body: &str) -> (String, impl Fn(&str) -> String) {
    let update = status_update_text(gates.pre_arm, gates.brief);
    let same_update = if gates.brief {
        format!("send the same brief update via {BRIEF}")
    } else {
        "write the same brief update as visible text".to_string()
    };
    let steps = if gates.pre_arm {
        format!(
            "3. **Briefly confirm**: {confirm_body} you're about to pick. {update}\n4. **Then, as the last action of this turn, decide whether the loop continues.** {decide_body}"
        )
    } else {
        format!(
            "3. **Decide whether the loop continues.** {decide_body}\n4. **After the wakeup is armed, briefly confirm**: {confirm_body} you picked. {update}"
        )
    };
    let pre_arm = gates.pre_arm;
    (steps, move |rearm: &str| {
        if pre_arm { format!("{same_update}, then {rearm}") } else { format!("{rearm}, then {same_update}") }
    })
}

fn default_body(file: Option<&LoopFile>, dynamic: bool, interval: &str, gates: Gates) -> String {
    let heading = match file {
        Some(file) => format!("## Loop tasks (from {})", file.path.display()),
        None => "## Autonomous-loop instructions (for the immediate execution and every fire)".to_string(),
    };
    let instructions = match file {
        Some(file) => file.content.clone(),
        None => {
            log_activation();
            preamble()
        }
    };
    let subject = if file.is_some() { "the loop.md tasks" } else { "the autonomous check" };
    if dynamic {
        let sentinel = if file.is_some() { LOOP_FILE_DYNAMIC } else { AUTONOMOUS_DYNAMIC };
        let opening = match file {
            Some(file) => format!(
                "# /loop \u{2014} loop.md tasks with dynamic pacing\n\nThe user invoked `/loop` with no prompt and no interval and has a loop-tasks file at `{}`. Run those tasks now, then self-pace the next iteration via {SCHEDULE_WAKEUP} \u{2014} no cron.",
                file.path.display()
            ),
            None => format!(
                "# /loop \u{2014} autonomous default with dynamic pacing\n\nThe user invoked `/loop` with no prompt and no interval. Run the autonomous check now, then self-pace the next iteration via {SCHEDULE_WAKEUP} \u{2014} no cron."
            ),
        };
        let what = match file {
            Some(file) => format!(
                "that you're running tasks from `{}` in dynamic-pacing mode, that you ran the first tick now",
                file.path.display()
            ),
            None => "that this is the autonomous default in dynamic-pacing mode, that you ran the check now".to_string(),
        };
        let decide = format!(
            "If the next check is worth running, call {SCHEDULE_WAKEUP} with:\n   - `delaySeconds`: with a {MONITOR} armed this is the fallback heartbeat (lean 1200\u{2013}1800s). Without one, pick based on what you observed this turn \u{2014} quiet branch? wait longer. Lots in flight? wait shorter. Read the tool's own description for cache-aware delay guidance.\n   - `reason`: one short sentence on why you picked that delay.\n   - `prompt`: the literal string `{sentinel}` \u{2014} the dynamic-mode sentinel expands at fire time to the full instructions (first fire / first fire post-compact / loop.md edited) or a dynamic-pacing-specific short reminder (subsequent fires). Do not pass the full instructions; that is handled automatically.\n   - `noop`: `true` if this tick changed nothing (\"still waiting\", \"quiet hold\"); `false` if it did something worth keeping. Consecutive `noop: true` ticks collapse in the terminal.\n   If it isn't, stop instead (step 6) \u{2014} re-arming is a per-turn choice, not a default."
        );
        let (steps, rearm) = steps_three_four(
            gates,
            &format!("{what}, whether a {MONITOR} is the primary wake signal, and what fallback delay"),
            &decide,
        );
        let action = format!(
            "1. **Run {subject} now**, following the instructions inlined below.\n2. **If the next tick is gated on an event** (CI finishing, a PR comment, a log line) and no {MONITOR} is already running for it: {}. Its events wake this loop immediately \u{2014} you do not wait for the {SCHEDULE_WAKEUP} deadline. {}\n{steps}\n5. **If woken by a `<task-notification>`** rather than this prompt: handle the event, then make the same decision. If the loop should continue, {}. If the event means the work is finished, stop (step 6).\n6. **To stop the loop** \u{2014} the task is complete, further iterations can't make progress, or the user asked you to stop \u{2014} call {SCHEDULE_WAKEUP} with `stop: true` (no other fields) and {TASK_STOP} any {MONITOR} you armed (use {TASK_LIST} to find the task ID if it is no longer in context).{} Stopping is the loop's normal ending \u{2014} the user can restart it anytime with /loop.{}",
            monitor_arming(),
            monitor_note("ticks"),
            rearm(&format!(
                "call {SCHEDULE_WAKEUP} again with `{sentinel}` and the same 1200\u{2013}1800s `delaySeconds` (the {MONITOR} remains the wake signal; the new wakeup is only the fallback heartbeat)"
            )),
            stop_outcome_sentence(gates),
            stop_push_sentence(gates),
        );
        return format!("{opening}\n\n## Action\n\n{action}\n\n{heading}\n\n{instructions}");
    }
    let sentinel = if file.is_some() { LOOP_FILE } else { AUTONOMOUS };
    let opening = match file {
        Some(file) => format!(
            "# /loop \u{2014} schedule loop.md tasks\n\nThe user invoked `/loop` with no prompt (input was empty or just the interval `{interval}`) and has a loop-tasks file at `{}`. Schedule a recurring cron that runs those tasks each tick, then run the first tick immediately.",
            file.path.display()
        ),
        None => format!(
            "# /loop \u{2014} schedule the autonomous default\n\nThe user invoked `/loop` with no prompt (input was empty or just the interval `{interval}`). Schedule the autonomous-loop default and then run the first autonomous check immediately."
        ),
    };
    let expansion = if file.is_some() {
        "it expands at fire time to the full loop.md contents on first delivery (and whenever loop.md has been edited since last fire), and to a short reminder on subsequent unchanged fires. The long instructions stay in the cached message-prefix."
    } else {
        "it expands at fire time to the full autonomous-loop instructions on first delivery, and to a short reminder on subsequent fires (the long instructions stay in the cached message-prefix)."
    };
    let days = crate::tools::cron::EXPIRY_DAYS;
    let confirm = match file {
        Some(file) => format!(
            "what's scheduled, the cron expression, the human-readable cadence, that it's running tasks from `{}`, that recurring tasks auto-expire after {days} days, and that the user can cancel sooner with {CRON_DELETE} (include the job ID).",
            file.path.display()
        ),
        None => format!(
            "what's scheduled, the cron expression, the human-readable cadence, that recurring tasks auto-expire after {days} days, and that they can cancel sooner with {CRON_DELETE} (include the job ID). Mention this is the autonomous default and that the autonomous-loop instructions are baked in."
        ),
    };
    format!(
        "{opening}\n\n## Action\n\n1. Convert `{interval}` to a 5-field cron expression. Supported suffixes: `s` \u{2192} ceil to nearest minute, `m` (minutes), `h` (hours), `d` (days). Examples: `5m` \u{2192} `*/5 * * * *`, `1h` \u{2192} `0 * * * *`, `1d` \u{2192} `0 0 * * *`. If the interval doesn't cleanly divide its unit, round to the nearest clean interval and tell the user what you rounded to.\n2. Call {CRON_CREATE} with:\n   - `cron`: the expression from step 1\n   - `prompt`: the literal string `{sentinel}` \u{2014} {expansion}\n   - `recurring`: `true`\n3. Briefly confirm: {confirm}\n4. **Then immediately run {subject} now**, following the instructions inlined below. Don't wait for the first cron fire.\n\n{heading}\n\n{instructions}"
    )
}

const INTERVAL_TABLE: &str = "| Interval pattern      | Cron expression     | Notes                                    |\n|-----------------------|---------------------|------------------------------------------|\n| `Nm` where N \u{2264} 59   | `*/N * * * *`     | every N minutes                          |\n| `Nm` where N \u{2265} 60   | `0 */H * * *`     | round to hours (H = N/60, must divide 24)|\n| `Nh` where N \u{2264} 23   | `0 */N * * *`     | every N hours                            |\n| `Nd`                | `0 0 */N * *`     | every N days at midnight local           |\n| `Ns`                | treat as `ceil(N/60)m` | cron minimum granularity is 1 minute  |\n\n**If the interval doesn't cleanly divide its unit** (e.g. `7m` \u{2192} `*/7 * * * *` gives uneven gaps at :56\u{2192}:00; `90m` \u{2192} 1.5h which cron can't express), pick the nearest clean interval and tell the user what you rounded to before scheduling.";

fn prompt_body(input: &str, gates: Gates) -> String {
    let decide = format!(
        "If the task needs another iteration, call {SCHEDULE_WAKEUP} with:\n   - `delaySeconds`: with a {MONITOR} armed this is the **fallback heartbeat** \u{2014} how long to wait if no event fires (lean 1200\u{2013}1800s; idle ticks more frequent than the task needs are pure overhead). Without a {MONITOR} this is the cadence \u{2014} pick based on what you observed. Read the tool's own description for cache-aware delay guidance.\n   - `reason`: one short sentence on why you picked that delay.\n   - `prompt`: the full original /loop input verbatim, prefixed with `/loop ` so the next firing re-enters this skill and continues the loop. For example, if the user typed `/loop check the deploy`, pass `/loop check the deploy` as the prompt.\n   - `noop`: `true` if this tick changed nothing (\"still waiting\", \"quiet hold\"); `false` if it did something worth keeping. Consecutive `noop: true` ticks collapse in the terminal.\n   If it doesn't need another iteration, stop instead (step 6) \u{2014} re-arming is a per-turn choice, not a default."
    );
    let (steps, rearm) = steps_three_four(
        gates,
        &format!("that you're self-pacing, whether a {MONITOR} is the primary wake signal, that you ran the task now, and what fallback delay"),
        &decide,
    );
    let dynamic = format!(
        "The user wants you to self-pace. Decide what makes the next iteration worth running \u{2014} a passage of time, or an observable event.\n\n1. **Run the parsed prompt now.** If it's a slash command, invoke it via the Skill tool; otherwise act on it directly.\n2. **If the next run is gated on an event** (CI finishing, a log line matching, a file changing, a PR comment) and no {MONITOR} is already running for it: {}. Its events arrive as `<task-notification>` messages and wake this loop immediately \u{2014} you do not wait for the {SCHEDULE_WAKEUP} deadline. {}\n{steps}\n5. **If you were woken by a `<task-notification>`** rather than this prompt: handle the event in the context of the loop task, then make the same decision. If the loop should continue, {}. If the event means the work is finished, stop (step 6).\n6. **To stop the loop** \u{2014} the task is complete, further iterations can't make progress, or the user asked you to stop \u{2014} call {SCHEDULE_WAKEUP} with `stop: true` (no other fields) and {TASK_STOP} any {MONITOR} you armed (use {TASK_LIST} to find the task ID if it is no longer in context).{} Stopping is the loop's normal ending \u{2014} the user can restart it anytime with /loop.{}",
        monitor_arming(),
        monitor_note("iterations"),
        rearm(&format!(
            "call {SCHEDULE_WAKEUP} again with the same `prompt` and the same 1200\u{2013}1800s `delaySeconds` from the schedule step above (the {MONITOR} remains the wake signal; the new wakeup is only the fallback heartbeat)"
        )),
        stop_outcome_sentence(gates),
        stop_push_sentence(gates),
    );
    let days = crate::tools::cron::EXPIRY_DAYS;
    format!(
        "# /loop \u{2014} schedule a recurring or self-paced prompt\n\nParse the input below into `[interval] <prompt\u{2026}>` and schedule it.\n\n## Parsing (in priority order)\n\n1. **Leading token**: if the first whitespace-delimited token matches `^\\d+[smhd]$` (e.g. `5m`, `2h`), that's the interval; the rest is the prompt.\n2. **Trailing \"every\" clause**: otherwise, if the input ends with `every <N><unit>` or `every <N> <unit-word>` (e.g. `every 20m`, `every 5 minutes`, `every 2 hours`), extract that as the interval and strip it from the prompt. Only match when what follows \"every\" is a time expression \u{2014} `check every PR` has no interval.\n3. **No interval**: otherwise, the entire input is the prompt and you'll self-pace dynamically (see \"Dynamic mode\" below).\n\nIf the resulting prompt is empty, show usage `/loop [interval] <prompt>` and stop.\n\nExamples:\n- `5m /babysit-prs` \u{2192} interval `5m`, prompt `/babysit-prs` (rule 1)\n- `check the deploy every 20m` \u{2192} interval `20m`, prompt `check the deploy` (rule 2)\n- `run tests every 5 minutes` \u{2192} interval `5m`, prompt `run tests` (rule 2)\n- `check the deploy` \u{2192} no interval \u{2192} dynamic mode, prompt `check the deploy` (rule 3)\n- `check every PR` \u{2192} no interval \u{2192} dynamic mode, prompt `check every PR` (rule 3 \u{2014} \"every\" not followed by time)\n- `5m` \u{2192} empty prompt \u{2192} show usage\n\n## Fixed-interval mode (rules 1 and 2)\n\nConvert the interval to a cron expression:\n\n{INTERVAL_TABLE}\n\nThen:\n1. Call {CRON_CREATE} with: `cron` (the expression above), `prompt` (the parsed prompt verbatim), `recurring: true`.\n2. Briefly confirm: what's scheduled, the cron expression, the human-readable cadence, that recurring tasks auto-expire after {days} days, and that the user can cancel sooner with {CRON_DELETE} (include the job ID).\n3. **Then immediately execute the parsed prompt now** \u{2014} don't wait for the first cron fire. If it's a slash command, invoke it via the Skill tool; otherwise act on it directly.\n\n## Dynamic mode (rule 3 \u{2014} no interval)\n\n{dynamic}\n\n## Input\n\n{input}"
    )
}

pub fn skill_body(args: &str, project: &Path, model: &str) -> String {
    let gates = Gates::for_model(model);
    let input = args.trim_matches(js_space);
    let every = every_interval(input);
    let bare = input.is_empty();
    if bare || is_interval(input) || every.is_some() {
        let interval = every.unwrap_or_else(|| if input.is_empty() { DEFAULT_INTERVAL.to_string() } else { input.to_string() });
        let file = read_loop_file(project);
        return default_body(file.as_ref(), bare, &interval, gates);
    }
    prompt_body(input, gates)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GATES: Gates = Gates { pre_arm: false, brief: false, push: false };
    static TURN: Mutex<()> = Mutex::new(());

    fn file(content: &str) -> Option<LoopFile> {
        Some(LoopFile { path: PathBuf::from("/p/.claude/loop.md"), content: content.to_string() })
    }

    #[test]
    fn the_autonomous_preamble_goes_out_once_until_a_compaction_resets_it() {
        let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        reset();
        let first = resolve_with(AUTONOMOUS_DYNAMIC, GATES, || None);
        assert!(first.starts_with("# Autonomous loop check\n"));
        assert!(first.contains("\n\n---\n\n# Autonomous loop tick (dynamic pacing)\n"));
        let second = resolve_with(AUTONOMOUS_DYNAMIC, GATES, || None);
        assert!(second.starts_with("# Autonomous loop tick (dynamic pacing)\n"));
        assert!(resolve_with(AUTONOMOUS, GATES, || None).starts_with("# Autonomous loop tick\n"));
        reset();
        assert!(resolve_with(AUTONOMOUS, GATES, || None).starts_with("# Autonomous loop check\n"));
    }

    #[test]
    fn a_tasks_file_is_delivered_whole_until_it_changes_or_goes() {
        let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        reset();
        let whole = resolve_with(LOOP_FILE_DYNAMIC, GATES, || file("- one"));
        assert!(whole.starts_with("# /loop tick \u{2014} tasks from /p/.claude/loop.md\n\nThe user configured"));
        assert!(whole.contains("\n\n---\n\n- one\n\n---\n\n# /loop tick \u{2014} loop.md tasks (dynamic pacing)\n"));
        let again = resolve_with(LOOP_FILE_DYNAMIC, GATES, || file("- one"));
        assert!(again.starts_with("# /loop tick \u{2014} loop.md tasks (dynamic pacing)\n"));
        let edited = resolve_with(LOOP_FILE_DYNAMIC, GATES, || file("- two"));
        assert!(edited.contains("\n\n---\n\n- two\n\n---\n\n"));
        let gone = resolve_with(LOOP_FILE_DYNAMIC, GATES, || None);
        assert!(gone.starts_with("# Autonomous loop check\n"));
        assert!(gone.contains("\n\n---\n\n# /loop tick \u{2014} loop.md absent (dynamic pacing)\n"));
        let gone_again = resolve_with(LOOP_FILE_DYNAMIC, GATES, || None);
        assert!(gone_again.starts_with("# /loop tick \u{2014} loop.md absent (dynamic pacing)\n"));
        assert!(resolve_with(LOOP_FILE_DYNAMIC, GATES, || file("- two")).starts_with("# /loop tick \u{2014} tasks from"));
        reset();
    }

    #[test]
    fn an_ordinary_prompt_goes_out_as_written() {
        let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        reset();
        assert_eq!(resolve_with("/loop check the deploy", GATES, || None), "/loop check the deploy");
    }

    #[test]
    fn a_long_tasks_file_is_cut_at_a_line_end_with_a_warning() {
        let text = (0..2000).map(|n| format!("- task {n} {}\n", "x".repeat(20))).collect::<String>();
        let cut = truncate(text.trim(), false);
        assert!(cut.ends_with("\n\n> WARNING: loop.md was truncated to 25000 bytes. Keep the task list concise."));
        let body = cut.trim_end_matches("\n\n> WARNING: loop.md was truncated to 25000 bytes. Keep the task list concise.");
        assert!(body.encode_utf16().count() <= LIMIT);
        assert!(body.ends_with('x') && body.lines().last().unwrap().starts_with("- task "));
        assert_eq!(truncate("short", false), "short");
        assert!(truncate("short", true).ends_with("Keep the task list concise."));
    }

    #[test]
    fn an_interval_alone_or_an_every_clause_alone_asks_for_no_prompt() {
        assert!(is_interval("5m") && is_interval("90s") && is_interval("2d"));
        assert!(!is_interval("m") && !is_interval("5") && !is_interval("5x") && !is_interval("5m check"));
        assert_eq!(every_interval("every 5 minutes").as_deref(), Some("5m"));
        assert_eq!(every_interval("Every 2 Hours").as_deref(), Some("2h"));
        assert_eq!(every_interval("every 3d").as_deref(), Some("3d"));
        assert_eq!(every_interval("every 90 seconds").as_deref(), Some("90s"));
        assert_eq!(every_interval("check every PR"), None);
        assert_eq!(every_interval("run tests every 5 minutes"), None);
    }
}
