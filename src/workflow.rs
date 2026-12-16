use std::collections::HashMap;
use std::future::Future;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::pin::Pin;
use std::sync::{atomic::{AtomicBool, Ordering}, Arc, LazyLock, Mutex};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use tokio::sync::{mpsc::UnboundedSender, Semaphore};

use crate::agent::AgentEvent;
use crate::tools::{Runtime, TaskInfo, ToolOutput};
use crate::workflow_js::WorkflowJsHost;

pub(crate) mod carry;
mod catalog;
pub(crate) use catalog::read_script;
pub(crate) mod history;
pub(crate) mod limit_wait;
pub(crate) mod progress;
pub(crate) mod save;

#[derive(Clone)]
struct Entry {
    key: String,
    output: Value,
    boundary: (u64, usize),
    messages: Vec<crate::api::Message>,
}

const UNREVIEWED: (u64, usize) = (u64::MAX, usize::MAX);

enum ReplayStep {
    Cached(Entry),
    Start,
    Truncate,
}

#[derive(Default)]
struct ReplayTally {
    calls: usize,
    hits: usize,
    recorded: usize,
    first_miss: Option<(usize, bool)>,
}

impl ReplayTally {
    fn next(&mut self, key: &str, entry: Option<&Entry>, started: Option<&String>, failed: bool) -> ReplayStep {
        self.calls += 1;
        if self.first_miss.is_some() {
            return ReplayStep::Start;
        }
        if !failed {
            match entry {
                Some(entry) if entry.key == key => {
                    self.hits += 1;
                    return ReplayStep::Cached(entry.clone());
                }
                // A stopped call can leave a hole before completed parallel calls.
                None if started.is_some_and(|previous| previous == key) => return ReplayStep::Start,
                _ => {}
            }
        }
        self.first_miss = Some((self.calls, failed));
        ReplayStep::Truncate
    }

    fn summary(&self) -> Option<String> {
        if self.recorded == 0 {
            return None;
        }
        let noun = if self.recorded == 1 { "result" } else { "results" };
        let head = if self.hits == 0 && self.first_miss.is_some() {
            format!("Resume matched nothing: 0 of the journal's {} saved {noun} served from cache.", self.recorded)
        } else {
            format!("Resume: {} of the journal's {} saved {noun} served from cache.", self.hits, self.recorded)
        };
        let Some((index, failed)) = self.first_miss else { return Some(head) };
        let why = if failed {
            "left no saved result in the earlier run (it failed, was skipped or refused, or its result could not be saved)"
        } else {
            "has no saved result (it or a call before it changed through a script edit, a reorder or different args, an earlier resume re-ran it without finishing, or the earlier run never started it)"
        };
        Some(format!("{head} Call {index} and every call after it run fresh, not from cache: it {why}."))
    }
}

struct Run {
    cancel: Arc<AtomicBool>,
    active: bool,
    entries: Vec<Option<Entry>>,
    description: String,
    name: String,
    ended: Arc<Ended>,
    task_id: String,
    paused: Arc<AtomicBool>,
    by_user: Arc<AtomicBool>,
    progress: Arc<progress::Tracker>,
    resume_target: Option<Arc<ResumeTarget>>,
}

struct ResumeTarget {
    script: PathBuf,
    args: Option<Value>,
    source: save::Source,
}

struct Ended {
    done: tokio::sync::watch::Sender<Option<&'static str>>,
}

impl Ended {
    fn new() -> Self {
        Self { done: tokio::sync::watch::channel(None).0 }
    }

    fn finish(&self, status: &'static str) {
        self.done.send_replace(Some(status));
    }
}

type Registry = HashMap<(String, String), Run>;
fn registry() -> &'static Mutex<Registry> {
    static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(|| Mutex::new(HashMap::new()));
    &REGISTRY
}

pub(crate) fn progress_for(rt: &Runtime, session: &str, run_id: &str, task_id: &str) -> Option<Arc<progress::Tracker>> {
    let registry = registry().lock().unwrap_or_else(|error| error.into_inner());
    let run = registry.get(&(rt.owner_session_id.clone(), run_id.to_string()))?;
    (run.task_id == task_id && run.progress.session == session).then(|| run.progress.clone())
}

pub(crate) fn workflow_name(rt: &Runtime, task_id: &str) -> Option<String> {
    let registry = registry().lock().unwrap_or_else(|error| error.into_inner());
    registry.get(&(rt.owner_session_id.clone(), task_id.to_string())).map(|run| run.name.clone())
}

pub(crate) fn panel_run(rt: &Runtime, task_id: &str) -> Option<(String, Arc<progress::Tracker>, Option<&'static str>)> {
    let registry = registry().lock().unwrap_or_else(|error| error.into_inner());
    registry.get(&(rt.owner_session_id.clone(), task_id.to_string()))
        .or_else(|| registry.iter().find_map(|((owner, _), run)| (*owner == rt.owner_session_id && run.task_id == task_id).then_some(run)))
        .map(|run| (run.name.clone(), run.progress.clone(), *run.ended.done.borrow()))
}

pub(crate) fn is_workflow_task(rt: &Runtime, task_id: &str) -> bool {
    let registry = registry().lock().unwrap_or_else(|error| error.into_inner());
    registry.iter().any(|((owner, _), run)| *owner == rt.owner_session_id && run.task_id == task_id)
}

struct PausedNotice {
    owner: String,
    run_id: String,
    text: String,
}

static PAUSED_NOTICES: Mutex<Vec<PausedNotice>> = Mutex::new(Vec::new());

fn hold_paused_notice(owner: &str, run_id: &str, text: String) {
    PAUSED_NOTICES.lock().unwrap_or_else(|error| error.into_inner())
        .push(PausedNotice { owner: owner.to_string(), run_id: run_id.to_string(), text });
}

fn drop_paused_notices(owner: &str, run_id: &str) {
    PAUSED_NOTICES.lock().unwrap_or_else(|error| error.into_inner())
        .retain(|notice| notice.owner != owner || notice.run_id != run_id);
}

pub(crate) fn take_paused_notices(rt: &Runtime) -> Vec<String> {
    let mut held = PAUSED_NOTICES.lock().unwrap_or_else(|error| error.into_inner());
    let (mine, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut *held).into_iter().partition(|notice| notice.owner == rt.owner_session_id);
    *held = rest;
    mine.into_iter().map(|notice| notice.text).collect()
}

pub(crate) fn control_agent(rt: &Runtime, session: &str, run_id: &str, task_id: &str, index: usize, agent_id: &str, action: progress::AgentAction) -> bool {
    if rt.current_conversation_id().ok().as_deref() != Some(session) || rt.abort.load(Ordering::SeqCst) {
        return false;
    }
    let registry = registry().lock().unwrap_or_else(|error| error.into_inner());
    registry.get(&(rt.owner_session_id.clone(), run_id.to_string())).is_some_and(|run| {
        run.active && !run.cancel.load(Ordering::SeqCst) && run.task_id == task_id && run.progress.session == session
            && run.progress.request(index, agent_id, action)
    })
}

pub(crate) fn has_panel_script(rt: &Runtime, session: &str, run_id: &str, task_id: &str, archived: bool) -> bool {
    let registry = registry().lock().unwrap_or_else(|error| error.into_inner());
    match registry.get(&(rt.owner_session_id.clone(), run_id.into())) {
        Some(run) => run.task_id == task_id && run.progress.session == session && run.resume_target.is_some(),
        None => archived,
    }
}

pub(crate) fn script_for_panel(rt: &Runtime, session: &str, run_id: &str, task_id: &str, archived: Option<&save::Source>) -> Result<String> {
    if uuid::Uuid::parse_str(session).is_err() || rt.current_conversation_id()? != session {
        bail!("Workflow session changed");
    }
    let target = {
        let registry = registry().lock().unwrap_or_else(|error| error.into_inner());
        match registry.get(&(rt.owner_session_id.clone(), run_id.into())) {
            Some(run) if run.task_id == task_id && run.progress.session == session => run.resume_target.clone(),
            Some(_) => bail!("Workflow attempt has changed"),
            None => None,
        }
    };
    let source = target.as_ref().map(|target| &target.source).or(archived).context("This run has no saved script")?;
    let base = crate::config::project_dir(&rt.cwd()).join(session).join("workflows/scripts");
    source.read(&base, run_id, task_id)
}

/// How an ended run left off, which names it in its resume prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResumeKind {
    Paused,
    Stopped,
    Failed,
}

/// A run this process started, has closed, and can resume: one the user
/// paused, one that was stopped, or one that failed. A finished run and one
/// carried to another session are not resumed from here.
fn resume_target(owner: &str, session: &str, run_id: &str, task_id: &str) -> Option<(Arc<ResumeTarget>, ResumeKind)> {
    let registry = registry().lock().unwrap_or_else(|error| error.into_inner());
    let run = registry.get(&(owner.to_string(), run_id.to_string()))?;
    if run.active || run.task_id != task_id || run.progress.session != session {
        return None;
    }
    let kind = if run.paused.load(Ordering::SeqCst) {
        ResumeKind::Paused
    } else {
        match *run.ended.done.borrow() {
            Some("stopped") => ResumeKind::Stopped,
            Some("failed") => ResumeKind::Failed,
            _ => return None,
        }
    };
    Some((run.resume_target.clone()?, kind))
}

pub(crate) fn can_resume(rt: &Runtime, session: &str, run_id: &str, task_id: &str) -> bool {
    resume_target(&rt.owner_session_id, session, run_id, task_id).is_some()
}

pub(crate) fn resume_from_panel(rt: &Runtime, run_id: &str, task_id: &str) -> Option<String> {
    let session = rt.current_conversation_id().ok()?;
    let (target, kind) = resume_target(&rt.owner_session_id, &session, run_id, task_id)?;
    Some(resume_prompt(kind, &target.script.to_string_lossy(), run_id, target.args.as_ref()))
}

struct TurnBudget {
    user_index: usize,
    generation: u64,
    total: Option<u64>,
    initial_output: u64,
}

static BUDGETS: LazyLock<Mutex<HashMap<String, Arc<TurnBudget>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn output_tokens(rt: &Runtime) -> u64 {
    rt.session_usage.lock().unwrap_or_else(|e| e.into_inner()).values().map(|usage| usage.output_tokens).sum()
}

pub fn begin_turn(rt: &Runtime) {
    let entries = rt.journal_snapshot();
    let Some((index, text)) = entries.iter().enumerate().rev().find_map(|(index, entry)| {
        let value: Value = serde_json::from_str(entry).ok()?;
        Some((index, value.get("user")?.as_str()?.to_string()))
    }) else { return; };
    let Some((generation, _)) = rt.journal_boundary_version() else { return; };
    let mut budgets = BUDGETS.lock().unwrap_or_else(|e| e.into_inner());
    if budgets.get(&rt.owner_session_id).is_some_and(|b| b.user_index == index && b.generation == generation) { return; }
    static TARGET: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)(?:^|\s)\+([0-9]+)([km])\b").unwrap());
    let total = TARGET.captures(&text).and_then(|captures| {
        let number = captures.get(1)?.as_str().parse::<u64>().ok()?;
        let multiplier = if captures.get(2)?.as_str().eq_ignore_ascii_case("m") { 1_000_000 } else { 1_000 };
        number.checked_mul(multiplier)
    });
    budgets.insert(rt.owner_session_id.clone(), Arc::new(TurnBudget { user_index: index, generation, total, initial_output: output_tokens(rt) }));
}

fn turn_budget(rt: &Runtime) -> Arc<TurnBudget> {
    BUDGETS.lock().unwrap_or_else(|e| e.into_inner()).get(&rt.owner_session_id).cloned().unwrap_or_else(|| Arc::new(TurnBudget {
        user_index: 0, generation: 0, total: None, initial_output: output_tokens(rt),
    }))
}

fn spent(rt: &Runtime, budget: &TurnBudget) -> u64 {
    output_tokens(rt).saturating_sub(budget.initial_output)
}

pub const STOP_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

pub struct Stopping {
    pub description: String,
    ended: Arc<Ended>,
}

impl Stopping {
    pub async fn ended_within(&self, limit: std::time::Duration) -> Option<&'static str> {
        let mut done = self.ended.done.subscribe();
        let status = match tokio::time::timeout(limit, done.wait_for(Option::is_some)).await {
            Ok(Ok(state)) => *state,
            _ => None,
        };
        status
    }
}

pub fn stop(rt: &Runtime, task_id: &str) -> Option<Stopping> {
    stop_run(&rt.owner_session_id, task_id)
}

pub(crate) fn stop_agent(rt: &Runtime, id: &str) -> Option<Result<(String, String)>> {
    stop_agent_in(&rt.owner_session_id, &rt.current_conversation_id().ok()?, rt.agent_task_id(), rt.abort.load(Ordering::SeqCst), id)
}

fn stop_agent_in(owner: &str, session: &str, caller: Option<&str>, abort: bool, id: &str) -> Option<Result<(String, String)>> {
    let registry = registry().lock().unwrap_or_else(|error| error.into_inner());
    registry.iter().find_map(|((run_owner, key), run)| {
        if run_owner != owner || key != &run.task_id || !run.active || run.progress.session != session {
            return None;
        }
        run.progress.stop_agent(id, caller, abort || run.cancel.load(Ordering::SeqCst))
            .map(|stop| stop.map(|label| (run.task_id.clone(), label)))
    })
}

pub(crate) fn append_agent_stop_hint(rt: &Runtime, out: &mut String) {
    if rt.agent_task_id().is_some() {
        return;
    }
    if let Ok(session) = rt.current_conversation_id() {
        append_owned_agent_stop_hint(&rt.owner_session_id, &session, out);
    }
}

fn append_owned_agent_stop_hint(owner: &str, session: &str, out: &mut String) {
    let registry = registry().lock().unwrap_or_else(|error| error.into_inner());
    let mut shown = 0;
    for ((run_owner, key), run) in registry.iter() {
        if run_owner != owner || key != &run.task_id || !run.active || run.progress.session != session {
            continue;
        }
        run.progress.read(|rows| {
            for (id, label) in rows.agents.values()
                .filter(|agent| agent.controllable())
                .filter_map(|agent| Some((agent.agent_id.as_deref()?, agent.label.as_str())))
                .take(20 - shown)
            {
                out.push_str(if shown == 0 { ". Workflow agents running: " } else { ", " });
                out.push_str(id);
                if !label.is_empty() {
                    out.push_str(" (");
                    out.extend(label.chars().map(|ch| match ch {
                        '`' | '\u{ff40}' | '\u{02cb}' | '\u{1fef}' | '\u{2035}' => '\'',
                        _ => ch,
                    }));
                    out.push(')');
                }
                shown += 1;
            }
        });
        if shown == 20 {
            break;
        }
    }
}

fn stop_run(session_id: &str, task_id: &str) -> Option<Stopping> {
    let registry = registry().lock().unwrap_or_else(|e| e.into_inner());
    let run = registry.get(&(session_id.to_string(), task_id.to_string())).filter(|run| run.active)?;
    run.cancel.store(true, Ordering::SeqCst);
    Some(Stopping { description: run.description.clone(), ended: run.ended.clone() })
}

pub fn stop_by_user(rt: &Runtime, task_id: &str) -> Option<Stopping> {
    let registry = registry().lock().unwrap_or_else(|e| e.into_inner());
    let run = registry.get(&(rt.owner_session_id.clone(), task_id.to_string())).filter(|run| run.active)?;
    run.by_user.store(true, Ordering::SeqCst);
    run.cancel.store(true, Ordering::SeqCst);
    Some(Stopping { description: run.description.clone(), ended: run.ended.clone() })
}

fn user_stop_notice(task_id: &str, tool_use_id: &str, description: &str, script_path: &str, run_id: &str, args: Option<&Value>) -> String {
    let escape = crate::agent::escape_agent_message;
    let recovery = format!("Its finished agent calls are saved. Only if the user asks you to resume it, call: {}", resume_call(script_path, run_id, args));
    format!(
        "<task-notification>\n<task-id>{}</task-id>\n<tool-use-id>{}</tool-use-id>\n<status>killed</status>\n<summary>{}</summary>\n<note>No result will follow unless the user has it resumed.</note>\n<recovery>{}</recovery>\n</task-notification>",
        escape(task_id),
        escape(tool_use_id),
        escape(&crate::tools::monitor::clipped_notice(&format!("Task \"{description}\" was stopped by the user"))),
        escape(&recovery),
    )
}

pub fn pause(rt: &Runtime, task_id: &str) -> Option<Stopping> {
    pause_run(&rt.owner_session_id, task_id)
}

fn pause_run(owner: &str, task_id: &str) -> Option<Stopping> {
    let registry = registry().lock().unwrap_or_else(|e| e.into_inner());
    let run = registry.get(&(owner.to_string(), task_id.to_string())).filter(|run| run.active)?;
    run.paused.store(true, Ordering::SeqCst);
    run.cancel.store(true, Ordering::SeqCst);
    Some(Stopping { description: run.description.clone(), ended: run.ended.clone() })
}

fn resume_call(script_path: &str, run_id: &str, args: Option<&Value>) -> String {
    let args = args.map(|args| format!(", args: {args}")).unwrap_or_default();
    let mut call = String::from("Workflow({scriptPath: '");
    for ch in script_path.chars() {
        match ch {
            '\'' => call.push_str("\\'"),
            '\\' => call.push_str("\\\\"),
            '\n' => call.push_str("\\n"),
            '\r' => call.push_str("\\r"),
            _ => call.push(ch),
        }
    }
    use std::fmt::Write;
    let _ = write!(call, "', resumeFromRunId: '{run_id}'{args}}})");
    call
}

fn resume_prompt(kind: ResumeKind, script_path: &str, run_id: &str, args: Option<&Value>) -> String {
    let (state, after) = match kind {
        ResumeKind::Paused => ("paused", ""),
        ResumeKind::Stopped => ("stopped", " The user asked for this after the stop."),
        ResumeKind::Failed => ("failed", " If an error in its script ended it, fix the script file first."),
    };
    format!(
        "Resume the {state} workflow by calling: {} \u{2014} agent() calls return cached results up to the first one that failed, no longer matches or never started.{after}",
        resume_call(script_path, run_id, args)
    )
}

pub fn stop_failure_notice(error: &str) -> String {
    format!("Couldn't stop the workflow: {error}")
}

fn resume_collision(session_id: &str, run_id: &str) -> Option<String> {
    let registry = registry().lock().unwrap_or_else(|e| e.into_inner());
    let run = registry.get(&(session_id.to_string(), run_id.to_string())).filter(|run| run.active)?;
    let task = &run.task_id;
    Some(format!("Workflow {run_id} is still running (task {task}). Stop it first with TaskStop({{taskId: \"{task}\"}}) before resuming."))
}

const UNMARKED_END: &str = "stopped or paused (for example via the UI \u{2014} this leaves no transcript marker)";
const UNFINISHED_SINGLY: usize = 20;

fn unfinished(subject: &str) -> String {
    format!("{subject} didn't finish before the previous session ended")
}

struct Launch {
    task_id: String,
    tool_use_id: String,
    name: Option<String>,
    run_id: Option<String>,
}

pub(crate) fn unfinished_at_resume(records: &[Value]) -> Vec<String> {
    static TASK_ID: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"<task-id>([^<]+)</task-id>").expect("task id pattern"));
    let mut launches: Vec<Launch> = Vec::new();
    let mut stop_calls = std::collections::HashSet::new();
    let mut ended = std::collections::HashSet::new();
    let texts = |record: &Value| -> Vec<String> {
        let mut out = Vec::new();
        match record.pointer("/message/content") {
            Some(Value::String(text)) => out.push(text.clone()),
            Some(Value::Array(blocks)) => out.extend(blocks.iter()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|block| block.get("text").and_then(Value::as_str).map(str::to_string))),
            _ => {}
        }
        if let Some(prompt) = record.pointer("/attachment/prompt").and_then(Value::as_str) {
            out.push(prompt.to_string());
        }
        out
    };
    for record in records {
        match record.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                for block in record.pointer("/message/content").and_then(Value::as_array).into_iter().flatten() {
                    let name = block.get("name").and_then(Value::as_str);
                    if block.get("type").and_then(Value::as_str) == Some("tool_use") && matches!(name, Some("TaskStop" | "KillShell" | "KillBash")) {
                        if let Some(id) = block.get("id").and_then(Value::as_str) {
                            stop_calls.insert(id.to_string());
                        }
                    }
                }
            }
            Some("user" | "attachment") => {
                for text in texts(record) {
                    if text.contains("<task-notification>") {
                        ended.extend(TASK_ID.captures_iter(&text).map(|found| found[1].to_string()));
                    }
                }
                let Some(result) = record.get("toolUseResult").filter(|result| result.is_object()) else { continue };
                let Some(tool_use_id) = record.pointer("/message/content").and_then(Value::as_array).into_iter().flatten()
                    .find_map(|block| (block.get("type").and_then(Value::as_str) == Some("tool_result")).then(|| block.get("tool_use_id").and_then(Value::as_str)).flatten())
                else { continue };
                let text = |key: &str| result.get(key).and_then(Value::as_str);
                if stop_calls.contains(tool_use_id) && text("task_type").is_some() {
                    if let Some(task) = text("task_id") {
                        ended.insert(task.to_string());
                    }
                }
                let Some(task_id) = text("taskId") else { continue };
                let well_formed = !task_id.is_empty() && task_id.len() <= 256
                    && task_id.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
                    && !task_id.starts_with("__orphan_summary");
                if text("status") == Some("async_launched") && text("taskType") == Some("local_workflow") && well_formed && !result.get("error").is_some_and(Value::is_string) {
                    launches.retain(|launch| launch.task_id != task_id);
                    launches.push(Launch {
                        task_id: task_id.to_string(),
                        tool_use_id: tool_use_id.to_string(),
                        name: text("workflowName").map(str::to_string),
                        run_id: text("runId").map(str::to_string),
                    });
                }
            }
            _ => {}
        }
    }
    launches.retain(|launch| !ended.contains(&launch.task_id));
    let escape = crate::agent::escape_agent_message;
    if launches.len() > UNFINISHED_SINGLY {
        let first: Vec<String> = launches.iter().take(UNFINISHED_SINGLY).map(|launch| escape(&launch.task_id)).collect();
        let ids = first.iter().cloned().chain(std::iter::once("__orphan_summary__:workflow".to_string()))
            .map(|id| format!("<task-id>{id}</task-id>")).collect::<Vec<_>>().join("\n");
        let named = if first.len() == launches.len() { format!("Task ids: {}.", first.join(", ")) } else { format!("First {UNFINISHED_SINGLY} task ids: {}.", first.join(", ")) };
        return vec![format!(
            "<task-notification>\n{ids}\n<status>stopped</status>\n<summary>{}. {named}</summary>\n<note>No completion record was found for them in the previous session. They may have been {UNMARKED_END}, or they may have been running when the previous Claude Code process exited. They have been marked stopped. Task ids in this notification beginning with \"__orphan_summary\" are internal scan markers, not tasks.</note>\n</task-notification>",
            unfinished(&format!("{} background workflow tasks", launches.len())),
        )];
    }
    static RUN_ID: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^wf_[a-z0-9-]{6,}$").expect("run id pattern"));
    launches.iter().map(|launch| {
        let name = launch.name.as_deref().map(|name| format!(" \"{}\"", crate::tools::task::notice_description(name))).unwrap_or_default();
        let run = launch.run_id.as_deref().filter(|run| RUN_ID.is_match(run))
            .and_then(|run| crate::tools::task::notice_field(run, 128, crate::tools::task::NoticeShape::Plain));
        let summary = unfinished(&format!("Background workflow{name}{}", run.as_deref().map(|run| format!(" (run {run})")).unwrap_or_default()));
        let pick_up = if run.is_some() {
            " To pick up where it left off, relaunch with Workflow({scriptPath, resumeFromRunId}) using the run id from the summary and the same args, if it had any \u{2014} agent() calls return cached results up to the first one that failed, no longer matches or never started."
        } else { "" };
        let note = format!("No completion record was found for it in the previous session. It may have been {UNMARKED_END}, or it may have been running when the previous Claude Code process exited.{pick_up}");
        format!(
            "<task-notification>\n<task-id>{}</task-id>\n<tool-use-id>{}</tool-use-id>\n<status>stopped</status>\n<summary>{summary}</summary>\n<note>{}</note>\n</task-notification>",
            escape(&launch.task_id), escape(&launch.tool_use_id), escape(&note),
        )
    }).collect()
}

fn close_run(session_id: &str, run_id: &str, task_id: &str, cancel: &AtomicBool, aborted: &AtomicBool, entries: Vec<Option<Entry>>) -> bool {
    let mut registry = registry().lock().unwrap_or_else(|e| e.into_inner());
    let cancelled = cancel.load(Ordering::SeqCst) || aborted.load(Ordering::SeqCst);
    cancel.store(true, Ordering::SeqCst);
    if let Some(run) = registry.get_mut(&(session_id.to_string(), run_id.to_string())) {
        run.active = false;
        run.entries = entries;
    }
    registry.remove(&(session_id.to_string(), task_id.to_string()));
    cancelled
}

struct Shared {
    rt: Arc<Runtime>,
    conversation_id: String,
    generation: u64,
    tx: UnboundedSender<AgentEvent>,
    tool_use_id: String,
    cancel: Arc<AtomicBool>,
    run_id: String,
    journal: Mutex<Journal>,
    output: Mutex<std::fs::File>,
    failure: Mutex<Option<String>>,
    logs: Mutex<String>,
    failures: Mutex<String>,
    delivery_boundary: Mutex<Option<(u64, usize)>>,
    entries: Mutex<Vec<Option<Entry>>>,
    slots: Arc<Semaphore>,
    budget: Arc<TurnBudget>,
    stats: Mutex<Stats>,
    progress: Arc<progress::Tracker>,
    started: std::time::Instant,
    failed_before: std::collections::HashSet<usize>,
    started_before: HashMap<usize, String>,
    replay: Mutex<ReplayTally>,
    refused_note: Mutex<Option<String>>,
    model_swaps: Mutex<std::collections::HashSet<String>>,
    limit_wait: limit_wait::LimitWait<WaitHost>,
}

struct WaitHost {
    shared: std::sync::Weak<Shared>,
}

impl limit_wait::Host for WaitHost {
    fn now_ms(&self) -> f64 {
        crate::quota_state::now_ms()
    }

    fn aborted(&self) -> bool {
        self.shared.upgrade().is_none_or(|shared| shared.cancel.load(Ordering::SeqCst) || shared.rt.abort.load(Ordering::SeqCst))
    }

    fn log(&self, line: &str) {
        let Some(shared) = self.shared.upgrade() else { return };
        let mut logs = shared.logs.lock().unwrap_or_else(|error| error.into_inner());
        logs.push_str(line);
        logs.push('\n');
    }

    fn changed(&self, status: Option<limit_wait::Status>) {
        if let Some(shared) = self.shared.upgrade() {
            shared.progress.set_limit_wait(status);
        }
    }

    fn may_wait(&self) -> bool {
        crate::usage_limits::subscriber()
            && self.switched_off().is_none()
            && crate::auto_resume::auto_arm_on()
            && self.attended()
            && !crate::auto_resume::host_blocks()
            && !crate::usage_limits::usage_based()
    }

    fn switched_off(&self) -> Option<limit_wait::Off> {
        if !crate::flags::on("tengu_linked_clover") || !crate::auto_resume::enabled() {
            return Some(limit_wait::Off::Killswitch);
        }
        let cwd = self.shared.upgrade()?.rt.cwd();
        (!crate::auto_resume::setting_on(&cwd)).then_some(limit_wait::Off::SettingOff)
    }

    fn attended(&self) -> bool {
        crate::transcript::interactive() && !crate::usage_limits::background()
    }

    fn account(&self) -> Option<String> {
        crate::oauth::account_now()
    }

    fn login_since(&self, armed_for: Option<&str>) -> crate::oauth::LoginSince {
        crate::oauth::login_since(armed_for)
    }

    fn reload_credentials(&self) {
        if let Some(shared) = self.shared.upgrade() {
            if let Err(error) = shared.rt.api.reload_credential() {
                crate::skills::debug_log_at("WARN", &format!("workflow usage-limit wait: credentials not reloaded: {error}"));
            }
        }
    }

    fn human_prompts(&self) -> u64 {
        crate::auto_resume::human_prompts()
    }

    fn announce_held(&self) {
        crate::auto_resume::announce_workflow_held();
    }

    fn jitter_ms(&self) -> f64 {
        let unit = (uuid::Uuid::new_v4().as_u128() >> 75) as f64 / (1u128 << 53) as f64;
        limit_wait::JITTER_FLOOR_MS + unit * (limit_wait::JITTER_MS - limit_wait::JITTER_FLOOR_MS)
    }

    fn sleep(&self, ms: f64) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(ms.max(0.0) as u64);
            while !self.aborted() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep_until(deadline.min(tokio::time::Instant::now() + std::time::Duration::from_millis(50))).await;
            }
        })
    }
}

fn rerun_arguments(arguments: &(String, Value)) -> (String, Value) {
    let (prompt, mut opts) = arguments.clone();
    let label = opts.get("label").and_then(Value::as_str).unwrap_or("Workflow agent").to_string();
    if let Some(map) = opts.as_object_mut() {
        map.insert("label".into(), Value::String(format!("{label}{}", limit_wait::RERUN_SUFFIX)));
    }
    (prompt, opts)
}

impl Shared {
    fn ensure_conversation(&self) -> Result<()> {
        if self.rt.current_conversation_id()? != self.conversation_id
            || self.rt.journal_boundary_version().map(|(generation, _)| generation) != Some(self.generation)
        {
            bail!("Workflow conversation or safety context changed");
        }
        Ok(())
    }

    fn note_model_swap(&self, label: &str, requested: &str, using: &str) {
        let key = format!("{label}\u{0}{requested}\u{0}{using}");
        if !self.model_swaps.lock().unwrap_or_else(|error| error.into_inner()).insert(key) {
            return;
        }
        let line = format!("[{label}] {}", crate::classifier_rules::model_swap_text(requested, using, crate::classifier_rules::ModelSwap::Restricted));
        let mut logs = self.logs.lock().unwrap_or_else(|error| error.into_inner());
        logs.push_str(&line);
        logs.push('\n');
    }
}

#[derive(Clone, Default)]
struct Stats {
    done: usize,
    error: usize,
    empty: usize,
}

impl Stats {
    fn returned(&mut self, output: &Value) {
        static EMPTY: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(r#"^(\[\s*\]|\{\s*\}|\{\s*"[^"]+"\s*:\s*\[\s*\]\s*\})$"#).unwrap()
        });
        self.done += 1;
        let empty = match output {
            Value::Null => true,
            Value::String(text) => text.trim().is_empty(),
            other => EMPTY.is_match(&other.to_string()),
        };
        if empty {
            self.empty += 1;
        }
    }

    fn usage_xml(&self, agent_count: usize, skipped: usize, tokens: u64, calls: u64, elapsed: std::time::Duration) -> String {
        format!(
            "\n<usage><agent_count>{agent_count}</agent_count><agents_done>{}</agents_done><agents_error>{}</agents_error><agents_skipped>{skipped}</agents_skipped><agents_empty_result>{}</agents_empty_result><subagent_tokens>{tokens}</subagent_tokens><tool_uses>{calls}</tool_uses><duration_ms>{}</duration_ms></usage>",
            self.done, self.error, self.empty, elapsed.as_millis(),
        )
    }
}

fn grouped(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn name_only() -> bool {
    crate::config::env_flag("CLAUDE_WORKFLOW_NAME_ONLY") == Some(true)
}

pub(crate) fn saved_slash_commands(cwd: &Path) -> Vec<crate::commands::CustomCommand> {
    if name_only() || !crate::tools::workflows_enabled() {
        return Vec::new();
    }
    static SAVED: crate::listing_watch::Memo<Vec<crate::commands::CustomCommand>> = crate::listing_watch::Memo::new();
    SAVED.get(cwd, || catalog::saved_slash(cwd))
}

fn named_workflows(rt: &Runtime) -> Vec<catalog::Workflow> {
    if name_only() { catalog::built_in() } else { catalog::all(&rt.cwd()) }
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Some(_) => true,
    }
}

struct Journal {
    file: std::fs::File,
    sequence: usize,
}

struct Host {
    shared: Arc<Shared>,
    depth: usize,
    phase: Mutex<Option<usize>>,
}

async fn wait_for_cancellation(rt: &Runtime, cancel: &AtomicBool) {
    let mut interval = tokio::time::interval(std::time::Duration::from_millis(50));
    loop {
        interval.tick().await;
        if cancel.load(Ordering::SeqCst) || rt.abort.load(Ordering::SeqCst) { return; }
    }
}

fn own_project_file(cwd: &Path, path: &Path) -> bool {
    use std::path::Component;
    if !path.components().all(|part| matches!(part, Component::Normal(_) | Component::RootDir | Component::Prefix(_))) {
        return false;
    }
    let dir = crate::config::project_dir(cwd);
    path.starts_with(&dir) || crate::platform::canonicalize(&dir).is_ok_and(|dir| path.starts_with(dir))
}

fn reviews_results(rt: &Runtime) -> bool {
    rt.policy.lock().unwrap_or_else(|error| error.into_inner()).mode == crate::permissions::Mode::Auto
}

async fn review_for_delivery(rt: &Runtime, messages: Vec<crate::api::Message>, report: String, tx: &UnboundedSender<AgentEvent>) -> Result<(u64, usize)> {
    if reviews_results(rt) {
        return crate::agent::review_cached_workflow(rt, messages, report, tx).await;
    }
    rt.journal_boundary_version().ok_or_else(|| anyhow!("Safety context unavailable for workflow result"))
}

async fn authorize_source_read(rt: &Arc<Runtime>, path: &Path, tool_use_id: &str, cancel: &Arc<AtomicBool>, boundary: Option<(u64, usize)>, tx: &UnboundedSender<AgentEvent>) -> Result<()> {
    let input = json!({"file_path":path.to_string_lossy()});
    if boundary.is_none() || boundary != rt.journal_boundary_version() { bail!("Safety context changed before workflow source read"); }
    let mut guard = rt.begin_safety_decision()?;
    let approval = async {
        let has_denial = rt.journal_has_denial();
        let verdict = {
            let policy = rt.policy.lock().unwrap_or_else(|e| e.into_inner());
            let cwd = rt.cwd();
            let verdict = policy.judge_at(&cwd, "Read", &input);
            let verdict = if has_denial { policy.review_after_rejection(&cwd, "Read", &input, verdict) } else { verdict };
            match verdict {
                crate::permissions::Verdict::Ask
                | crate::permissions::Verdict::Deny(crate::permissions::Denial { code: "workingDir" | "mode:dontAsk", .. })
                    if own_project_file(&cwd, path) && policy.matched_rule(&cwd, "Read", &input, false).is_none() =>
                {
                    crate::permissions::Verdict::Allow("other")
                }
                other => other,
            }
        };
        let entry = crate::classifier::journal_entry("Read", &input).ok_or_else(|| anyhow!("Cannot represent workflow source read"))?;
        let source = match verdict {
            crate::permissions::Verdict::Allow(reason) => {
                rt.journal_push(entry);
                if reason.is_empty() { "policy" } else { reason }
            }
            crate::permissions::Verdict::Classify => {
                let entries = rt.journal_push_snapshot(entry).ok_or_else(|| anyhow!("Safety context unavailable for workflow source read"))?;
                if !crate::agent::ensure_auto_classifier_notice(rt, tx).await {
                    rt.record_private_classifier_denial("Read", &input, "system", "Classifier billing notice was not acknowledged", tool_use_id, None)?;
                    bail!("Classifier billing notice was not acknowledged");
                }
                if boundary != rt.journal_boundary_version() { bail!("Safety context changed before workflow source read"); }
                let context = rt.classifier_context()?;
                if !matches!(crate::classifier::classify(&rt.api, &context, &entries, true).await, crate::classifier::Outcome::Allow) {
                    rt.record_private_classifier_denial("Read", &input, "classifier", "Workflow source read was not approved", tool_use_id, None)?;
                    bail!("Workflow source read was not approved");
                }
                "classifier"
            }
            _ => {
                rt.journal_push(entry);
                rt.record_private_classifier_denial("Read", &input, "policy", "Workflow source read is not permitted", tool_use_id, None)?;
                bail!("Workflow source read is not permitted");
            }
        };
        if boundary != rt.journal_boundary_version() { bail!("Safety context changed before workflow source read"); }
        let pre = rt.hooks.run(crate::hooks::HookEvent::PreToolUse, Some("Read"), &input).await;
        if pre.blocked {
            rt.record_private_classifier_denial("Read", &input, "hook", "Workflow source read was blocked by a hook", tool_use_id, None)?;
            bail!("Workflow source read was blocked by a hook");
        }
        if cancel.load(Ordering::SeqCst) || rt.abort.load(Ordering::SeqCst) { bail!("Workflow cancelled"); }
        if boundary.is_none() || boundary != rt.journal_boundary_version() { bail!("Safety context changed before workflow source read"); }
        rt.record_private_safety_authorization("Read", &input, source, tool_use_id, None, boundary, true)?;
        Ok(())
    };
    let approval: Result<()> = tokio::select! {
        biased;
        _ = wait_for_cancellation(rt, cancel) => Err(anyhow!("Workflow cancelled")),
        result = approval => result,
    };
    if let Some(guard) = guard.take() {
        if let Err(error) = guard.finish() { rt.fail_safety_durability(); return Err(error); }
    }
    approval
}

async fn read_source(rt: &Arc<Runtime>, path: &Path, tool_use_id: &str, cancel: &Arc<AtomicBool>, tx: &UnboundedSender<AgentEvent>, generation: u64) -> Result<String> {
    if !rt.enabled_tools.iter().any(|name| name == "Read") {
        bail!("Workflow source read is unavailable in this session");
    }
    let path = if path.is_absolute() { path.to_path_buf() } else { rt.cwd().join(path) };
    let read_boundary = rt.journal_boundary_version();
    if read_boundary.map(|(current, _)| current) != Some(generation) { bail!("Safety context changed before workflow source read"); }
    authorize_source_read(rt, &path, tool_use_id, cancel, read_boundary, tx).await?;
    let target = path.clone();
    let canonical = tokio::task::spawn_blocking(move || crate::platform::canonicalize(target));
    tokio::pin!(canonical);
    let mut interval = tokio::time::interval(std::time::Duration::from_millis(50));
    let canonical = loop {
        tokio::select! {
            result = &mut canonical => break result??,
            _ = interval.tick() => if cancel.load(Ordering::SeqCst) || rt.abort.load(Ordering::SeqCst) { bail!("Workflow cancelled"); },
        }
    };
    if path != canonical {
        authorize_source_read(rt, &canonical, tool_use_id, cancel, read_boundary, tx).await?;
    }
    let target = canonical.clone();
    let read = tokio::task::spawn_blocking(move || -> Result<String> {
        #[cfg(unix)]
        let mut file = std::fs::OpenOptions::new().read(true).custom_flags(crate::platform::O_NONBLOCK | crate::platform::O_NOFOLLOW | crate::platform::O_CLOEXEC).open(&target)?;
        #[cfg(not(unix))]
        let mut file = std::fs::File::open(&target)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() { bail!("Workflow source must be a regular file"); }
        if metadata.len() > 524_288 { bail!("Workflow script exceeds the size limit"); }
        #[cfg(target_os = "macos")]
        {
            use std::os::fd::AsRawFd;
            let mut actual = [0u8; libc::PATH_MAX as usize];
            if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, actual.as_mut_ptr()) } != 0 {
                bail!("Cannot verify workflow source path");
            }
            let end = actual.iter().position(|byte| *byte == 0).ok_or_else(|| anyhow!("Cannot verify workflow source path"))?;
            use std::os::unix::ffi::OsStrExt;
            if Path::new(std::ffi::OsStr::from_bytes(&actual[..end])) != target { bail!("Workflow source path changed during authorization"); }
        }
        let mut bytes = Vec::new();
        (&mut file).take(524_289).read_to_end(&mut bytes)?;
        if bytes.len() > 524_288 { bail!("Workflow script exceeds the size limit"); }
        Ok(String::from_utf8(bytes)?.replace("\r\n", "\n"))
    });
    tokio::pin!(read);
    let mut interval = tokio::time::interval(std::time::Duration::from_millis(50));
    loop {
        tokio::select! {
            result = &mut read => {
                let source = result.context("Workflow source reader failed")??;
                if read_boundary.is_none() || read_boundary != rt.journal_boundary_version() {
                    bail!("Safety context changed during workflow source read");
                }
                let input = json!({"file_path":canonical.to_string_lossy()});
                let post = tokio::select! {
                    biased;
                    _ = wait_for_cancellation(rt, cancel) => bail!("Workflow cancelled"),
                    post = rt.hooks.run(crate::hooks::HookEvent::PostToolUse, Some("Read"), &input) => post,
                };
                if post.blocked { bail!("Workflow source read was blocked by a hook"); }
                if read_boundary != rt.journal_boundary_version() { bail!("Safety context changed during workflow source read"); }
                return Ok(source);
            }
            _ = interval.tick() => if cancel.load(Ordering::SeqCst) || rt.abort.load(Ordering::SeqCst) { bail!("Workflow cancelled"); },
        }
    }
}

async fn resolve(rt: &Arc<Runtime>, input: &Value, tool_use_id: &str, cancel: &Arc<AtomicBool>, tx: &UnboundedSender<AgentEvent>, generation: u64) -> Result<String> {
    if let Some(path) = input.get("scriptPath").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        return read_source(rt, Path::new(path), tool_use_id, cancel, tx, generation).await;
    }
    if let Some(script) = input.get("script").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        return Ok(script.to_string());
    }
    let name = input.get("name").and_then(Value::as_str).unwrap_or("");
    let list = named_workflows(rt);
    let Some(found) = list.iter().find(|workflow| workflow.name == name) else {
        bail!("{}", catalog::not_found(name, &list));
    };
    match &found.path {
        None => Ok(found.script.clone()),
        Some(path) => read_source(rt, path, tool_use_id, cancel, tx, generation).await,
    }
}

pub(crate) fn permission_input(cwd: &Path, input: &Value) -> Value {
    let mut resolved = input.clone();
    let script = if let Some(path) = input.get("scriptPath").and_then(Value::as_str).filter(|path| !path.is_empty()) {
        std::fs::read_to_string(cwd.join(path)).ok()
    } else if let Some(name) = input.get("name").and_then(Value::as_str).filter(|name| !name.is_empty()) {
        let list = if name_only() { catalog::built_in() } else { catalog::all(cwd) };
        list.into_iter().find(|workflow| workflow.name == name).and_then(|found| match found.path {
            None => Some(found.script),
            Some(path) => std::fs::read_to_string(path).ok(),
        })
    } else {
        None
    };
    if let (Some(script), Some(object)) = (script, resolved.as_object_mut()) {
        object.insert("script".into(), Value::String(script));
    }
    resolved
}

fn call_key(input: &Value) -> Result<String> {
    use sha2::Digest;
    Ok(format!("{:x}", sha2::Sha256::digest(serde_json::to_vec(input)?)))
}

#[allow(clippy::too_many_arguments)]
fn journal_agent(rt: &Runtime, run_id: &str, journal: &Mutex<Journal>, record: Value, key: &str, agent_id: &str, output: &Value, session_id: &str) -> Result<()> {
    let mut journal = journal.lock().map_err(|_| anyhow!("workflow journal lock poisoned"))?;
    write_event(rt, run_id, &mut journal, record)?;
    writeln!(journal.file, "{}", json!({"type": "result", "key": key, "agentId": agent_id, "result": output, "sessionId": session_id}))?;
    journal.file.sync_data()?;
    Ok(())
}

fn private_directory(path: &Path) -> Result<()> {
    artifact_directory(path, true)
}

/// A folder the reference shares with other session data (`subagents`, the
/// task output folder) keeps the mode the reference gives it, 0775 under a
/// umask of 002; only its owner is checked.
fn shared_directory(path: &Path) -> Result<()> {
    artifact_directory(path, false)
}

fn artifact_directory(path: &Path, private: bool) -> Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::fs::OpenOptions::new().read(true).custom_flags(crate::platform::O_DIRECTORY | crate::platform::O_NOFOLLOW | crate::platform::O_CLOEXEC).open(path)?;
        let metadata = dir.metadata()?;
        if !metadata.is_dir() || metadata.uid() != unsafe { libc::geteuid() } { bail!("Workflow artifact directory is not owned by this user"); }
        if private {
            dir.set_permissions(std::fs::Permissions::from_mode(0o700))?;
        }
    }
    #[cfg(not(unix))]
    {
        if !std::fs::symlink_metadata(path)?.is_dir() { bail!("Workflow artifact directory is not a directory"); }
    }
    Ok(())
}

fn private_file(path: &Path, read: bool, append: bool, create_new: bool) -> Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(read).write(!read).append(append).create_new(create_new);
    #[cfg(unix)]
    options.mode(0o600).custom_flags(crate::platform::O_NOFOLLOW | crate::platform::O_CLOEXEC | crate::platform::O_NONBLOCK);
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() { bail!("Workflow artifact is not a regular file"); }
    #[cfg(unix)]
    if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o077 != 0 || metadata.nlink() != 1 {
        bail!("Workflow artifact is not a private, uniquely linked file owned by this user");
    }
    Ok(file)
}

fn read_resume_journal(path: &Path, run_id: &str) -> Result<String> {
    let file = match private_file(path, true, false, false) {
        Err(error) if error.downcast_ref::<std::io::Error>().is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) => {
            bail!("No journal found for workflow run {run_id}, so there is nothing to resume. To run the workflow from the start, call Workflow again without resumeFromRunId.");
        }
        result => result?,
    };
    const MAX_JOURNAL: u64 = 256 * 1024 * 1024;
    if file.metadata()?.len() > MAX_JOURNAL { bail!("Workflow journal exceeds the size limit"); }
    let mut text = String::new();
    file.take(MAX_JOURNAL + 1).read_to_string(&mut text)?;
    if text.len() as u64 > MAX_JOURNAL { bail!("Workflow journal exceeds the size limit"); }
    check_resume_journal(run_id, &text)?;
    Ok(text)
}

fn append(file: &Mutex<std::fs::File>, text: &str) -> Result<()> {
    let mut file = file.lock().map_err(|_| anyhow!("workflow output lock poisoned"))?;
    file.write_all(text.as_bytes())?;
    file.write_all(b"\n")?;
    file.flush()?;
    Ok(())
}

fn journal_event(rt: &Runtime, run_id: &str, journal: &Mutex<Journal>, event: Value) -> Result<()> {
    let mut journal = journal.lock().map_err(|_| anyhow!("workflow journal lock poisoned"))?;
    write_event(rt, run_id, &mut journal, event)
}

fn write_event(rt: &Runtime, run_id: &str, journal: &mut Journal, mut event: Value) -> Result<()> {
    event["runId"] = json!(run_id);
    event["sequence"] = json!(journal.sequence);
    use sha2::Digest;
    let digest = format!("{:x}", sha2::Sha256::digest(serde_json::to_vec(&event)?));
    let mut record = json!({"type":event["type"], "runId":run_id, "sequence":journal.sequence, "digest":digest});
    if let Some(index) = event.get("index") { record["index"] = index.clone(); }
    // A call's `started` line names the key it started under, as `result` does.
    if let Some(key) = event.get("key") { record["key"] = key.clone(); }
    if rt.session_persistence {
        let mut session = rt.classifier_session.lock().map_err(|_| anyhow!("session safety lock poisoned"))?;
        let receipt = session.as_mut().ok_or_else(|| anyhow!("Cannot persist workflow safety receipt"))?.record_workflow_receipt(record.clone())?;
        record["receipt"] = json!(receipt);
    }
    writeln!(journal.file, "{record}")?;
    journal.file.sync_data()?;
    journal.sequence += 1;
    Ok(())
}

#[derive(Default)]
struct Saved {
    entries: Vec<Option<Entry>>,
    failed: std::collections::HashSet<usize>,
    started: HashMap<usize, String>,
    lines: usize,
}

#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct JournalLine {
    #[serde(rename = "type")]
    kind: Value,
    index: Value,
    key: Value,
    result: Option<Value>,
    #[serde(rename = "hiddenScriptSha256")]
    hidden_script: Present,
}

#[derive(Default)]
struct Present(bool);
impl<'de> serde::Deserialize<'de> for Present {
    fn deserialize<D: serde::Deserializer<'de>>(reader: D) -> std::result::Result<Self, D::Error> {
        <serde::de::IgnoredAny as serde::Deserialize>::deserialize(reader).map(|_| Present(true))
    }
}

fn load_journal(text: &str) -> Saved {
    let mut saved = Saved { lines: text.lines().count(), ..Saved::default() };
    let mut call = None;
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let Ok(record) = serde_json::from_str::<JournalLine>(line) else {
            call = None;
            continue;
        };
        let index = record.index.as_u64().and_then(|index| usize::try_from(index).ok()).filter(|index| *index < 1000);
        match record.kind.as_str() {
            Some("agent") => call = index,
            Some("result") => {
                let (Some(index), Some(key)) = (call.take(), record.key.as_str()) else { continue };
                let output = record.result.unwrap_or(Value::Null);
                let text = match &output { Value::String(text) => text.clone(), value => value.to_string() };
                let messages = vec![crate::api::Message::assistant_blocks(vec![crate::api::ContentBlock::Text { text, cache_control: None }])];
                if saved.entries.len() <= index {
                    saved.entries.resize(index + 1, None);
                }
                saved.entries[index] = Some(Entry { key: key.to_string(), output, boundary: UNREVIEWED, messages });
                saved.failed.remove(&index);
            }
            Some("truncate") => {
                call = None;
                if let Some(index) = index {
                    saved.entries.truncate(index);
                    saved.failed.retain(|failed| *failed < index);
                    saved.started.retain(|started, _| *started < index);
                }
            }
            Some("started") => {
                if let (Some(index), Some(key)) = (index, record.key.as_str()) {
                    saved.started.insert(index, key.to_string());
                }
            }
            Some("failed") => {
                if let Some(index) = index {
                    saved.failed.insert(index);
                }
            }
            _ => {}
        }
    }
    saved
}

fn run_folder(dir: &Path) -> Result<PathBuf> {
    if !std::fs::symlink_metadata(dir).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Ok(dir.to_path_buf());
    }
    let resolved = crate::platform::canonicalize(dir)?;
    let tail = |path: &Path| path.components().rev().take(3).map(|part| part.as_os_str().to_owned()).collect::<Vec<_>>();
    if tail(&resolved) != tail(dir) {
        bail!("the run folder {} is a link to somewhere else, so its journal was not used. Remove the link and start the run again.", dir.display());
    }
    Ok(resolved)
}

async fn deliver_final(shared: &Shared, value: Option<Value>, initial_boundary: Option<(u64, usize)>) -> Result<Option<Value>> {
    let logs = shared.logs.lock().map_err(|_| anyhow!("workflow log lock poisoned"))?.clone();
    let shown = value.as_ref().map_or_else(|| "undefined".to_string(), Value::to_string);
    let failures = shared.failures.lock().map_err(|_| anyhow!("workflow log lock poisoned"))?.clone();
    let mut report = if logs.is_empty() { shown } else { format!("Workflow log:\n{logs}\n\nWorkflow result:\n{shown}") };
    if !failures.is_empty() {
        report.push_str(&format!("\n\nWorkflow failures:\n{failures}"));
    }
    let boundary = shared.rt.journal_boundary_version().ok_or_else(|| anyhow!("Safety context unavailable for workflow result"))?;
    let count = shared.replay.lock().map_err(|_| anyhow!("workflow journal lock poisoned"))?.calls;
    let entries: Vec<Entry> = shared.entries.lock().map_err(|_| anyhow!("workflow journal lock poisoned"))?
        .iter().take(count).filter_map(Clone::clone).collect();
    if !entries.is_empty() || initial_boundary != Some(boundary) {
        let transcript = if entries.is_empty() {
            vec![crate::api::Message::assistant_blocks(vec![crate::api::ContentBlock::Text {
                text: report.clone(),
                cache_control: None,
            }])]
        } else {
            entries.into_iter().flat_map(|entry| entry.messages).collect()
        };
        let reviewed = tokio::select! {
            biased;
            _ = wait_for_cancellation(&shared.rt, &shared.cancel) => bail!("Workflow cancelled"),
            result = review_for_delivery(&shared.rt, transcript, report.clone(), &shared.tx) => result?,
        };
        if reviewed != boundary { bail!("Safety context changed during workflow result review"); }
    }
    if shared.cancel.load(Ordering::SeqCst) || shared.rt.abort.load(Ordering::SeqCst) { bail!("Workflow cancelled"); }
    if !shared.rt.journal_deliver_ephemeral_agent_report(Some(boundary), "workflow result", &report)? {
        bail!("Safety context changed before workflow result delivery");
    }
    *shared.delivery_boundary.lock().map_err(|_| anyhow!("workflow delivery lock poisoned"))? = Some(boundary);
    Ok(value)
}

impl WorkflowJsHost for Host {
    fn call(&self, operation: &str, args: Vec<Value>, cancelled: Arc<AtomicBool>) -> Pin<Box<dyn Future<Output = std::result::Result<Value, String>> + Send + '_>> {
        let operation = operation.to_owned();
        Box::pin(async move { self.dispatch(&operation, args, cancelled).await.map_err(|e| e.to_string()) })
    }
}

impl Host {
    async fn dispatch(&self, operation: &str, args: Vec<Value>, cancelled: Arc<AtomicBool>) -> Result<Value> {
        if cancelled.load(Ordering::SeqCst) || self.shared.cancel.load(Ordering::SeqCst) || self.shared.rt.abort.load(Ordering::SeqCst) { bail!("Workflow cancelled"); }
        match operation {
            "phase" | "log" | "failure" => {
                let text = args.first().and_then(Value::as_str).ok_or_else(|| anyhow!("{operation} requires a string"))?;
                let text: String = text.chars().filter(|c| !c.is_control() || *c == '\n' || *c == '\t').collect();
                let store = if operation == "failure" { &self.shared.failures } else { &self.shared.logs };
                let mut logs = store.lock().map_err(|_| anyhow!("workflow log lock poisoned"))?;
                if logs.len().saturating_add(text.len()).saturating_add(1) > 4 * 1024 * 1024 {
                    *self.shared.failure.lock().unwrap_or_else(|e| e.into_inner()) = Some("Workflow log exceeds the size limit".into());
                    self.shared.cancel.store(true, Ordering::SeqCst);
                    bail!("Workflow log exceeds the size limit");
                }
                logs.push_str(&text);
                logs.push('\n');
                drop(logs);
                if operation == "phase" {
                    *self.phase.lock().unwrap_or_else(|error| error.into_inner()) = self.shared.progress.phase(&text);
                }
                Ok(Value::Null)
            }
            "spent" => Ok(json!(spent(&self.shared.rt, &self.shared.budget))),
            // A timer: the script's setTimeout waits here, off the JS thread.
            "sleep" => {
                let ms = args.first().and_then(Value::as_f64).unwrap_or(0.0).clamp(0.0, 2_147_483_647.0) as u64;
                tokio::select! {
                    biased;
                    _ = wait_for_cancellation(&self.shared.rt, &cancelled) => bail!("Workflow cancelled"),
                    _ = tokio::time::sleep(std::time::Duration::from_millis(ms)) => Ok(Value::Null),
                }
            }
            "agent" => self.agent(args, cancelled).await,
            "workflow" => {
                if self.depth != 0 { bail!("workflow() cannot be called from within a child workflow \u{2014} nesting is limited to one level. Inline the inner script or call its agents directly."); }
                let reference = args.first().cloned().unwrap_or(Value::Null);
                let rt = &self.shared.rt;
                let (label, source) = if let Some(name) = reference.as_str() {
                    let list = named_workflows(rt);
                    let Some(found) = list.iter().find(|workflow| workflow.name == name) else {
                        let names: Vec<&str> = list.iter().map(|workflow| workflow.name.as_str()).collect();
                        let available = if names.is_empty() { "(none)".to_string() } else { names.join(", ") };
                        bail!("workflow('{name}'): no workflow with that name. Available: {available}");
                    };
                    let source = match &found.path {
                        None => found.script.clone(),
                        Some(path) => read_source(rt, path, &self.shared.tool_use_id, &cancelled, &self.shared.tx, self.shared.generation).await?,
                    };
                    (format!("workflow('{name}')"), source)
                } else if let Some(path) = reference.get("scriptPath").and_then(Value::as_str) {
                    if name_only() {
                        bail!("workflow({{scriptPath}}): this session restricts workflows to named bundled workflows (CLAUDE_WORKFLOW_NAME_ONLY is set) \u{2014} nest with workflow('<name>') instead.");
                    }
                    let label = format!("workflow({{scriptPath: '{path}'}})");
                    let source = read_source(rt, Path::new(path), &self.shared.tool_use_id, &cancelled, &self.shared.tx, self.shared.generation)
                        .await
                        .map_err(|error| anyhow!("{label}: {error}"))?;
                    (label, source)
                } else {
                    bail!("workflow() expects a workflow name (string) or {{scriptPath: string}}");
                };
                if let Err(error) = crate::workflow_parse::check(&source) { bail!("{label}: {}", crate::workflow_parse::report(&source, &error)); }
                let meta = crate::workflow_metadata::parse(&source).map_err(|error| anyhow!("{label}: {error}"))?;
                let body = crate::workflow_js::compile(&source, cancelled.clone()).await?.map_err(|error| anyhow!("{label}: {error}"))?;
                for title in meta.get("phases").and_then(Value::as_array).into_iter().flatten()
                    .filter_map(|phase| phase.get("title").and_then(Value::as_str))
                {
                    self.shared.progress.phase(title);
                }
                let phase = *self.phase.lock().unwrap_or_else(|error| error.into_inner());
                let host: Arc<dyn WorkflowJsHost> = Arc::new(Host { shared: self.shared.clone(), depth: 1, phase: Mutex::new(phase) });
                Ok(crate::workflow_js::execute(&body, args.get(1).cloned(), self.shared.budget.total, host, cancelled).await?.unwrap_or(Value::Null))
            }
            _ => bail!("Unknown workflow operation"),
        }
    }

    async fn agent(&self, args: Vec<Value>, cancelled: Arc<AtomicBool>) -> Result<Value> {
        let prompt = args.first().and_then(Value::as_str).ok_or_else(|| anyhow!("agent requires a prompt string"))?.to_string();
        let opts = args.get(1).cloned().unwrap_or_else(|| json!({}));
        let input = json!({"prompt": prompt, "opts": opts});
        let key = call_key(&input)?;
        let (index, cached) = {
            let mut replay = self.shared.replay.lock().map_err(|_| anyhow!("workflow journal lock poisoned"))?;
            let index = replay.calls;
            if index >= 1000 { bail!("Workflow agent() call cap reached (1000). This usually means a loop using budget.remaining() never terminates because no token budget was set \u{2014} remaining() returns Infinity when budget.total is null. Add a hard iteration cap to the loop, or pass a token budget."); }
            let step = {
                let entries = self.shared.entries.lock().map_err(|_| anyhow!("workflow journal lock poisoned"))?;
                replay.next(&key, entries.get(index).and_then(Option::as_ref),
                    self.shared.started_before.get(&index), self.shared.failed_before.contains(&index))
            };
            if matches!(step, ReplayStep::Truncate) {
                self.shared.ensure_conversation()?;
                if let Err(error) = journal_event(&self.shared.rt, &self.shared.run_id, &self.shared.journal, json!({"type":"truncate","index":index})) {
                    *self.shared.failure.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!("Could not write workflow journal: {error}"));
                    self.shared.cancel.store(true, Ordering::SeqCst);
                    return Err(error);
                }
                self.shared.entries.lock().map_err(|_| anyhow!("workflow journal lock poisoned"))?.truncate(index);
                if let Some(line) = replay.summary() {
                    let mut logs = self.shared.logs.lock().map_err(|_| anyhow!("workflow log lock poisoned"))?;
                    logs.push_str(&line);
                    logs.push('\n');
                }
            }
            let cached = if let ReplayStep::Cached(entry) = step {
                Some(entry)
            } else {
                if let Err(error) = journal_event(&self.shared.rt, &self.shared.run_id, &self.shared.journal, json!({"type":"started","index":index,"key":key})) {
                    crate::skills::debug_log_at("WARN", &format!("workflow journal started-append failed: {error}"));
                }
                None
            };
            (index, cached)
        };
        let phase = *self.phase.lock().unwrap_or_else(|error| error.into_inner());
        self.shared.progress.queue(index, phase, &opts);
        let result = self.run_agent(index, cached, prompt, opts, input, key, &cancelled).await;
        if let Err(error) = &result {
            let stopped = cancelled.load(Ordering::SeqCst) || self.shared.cancel.load(Ordering::SeqCst)
                || self.shared.rt.abort.load(Ordering::SeqCst);
            self.shared.progress.failed(index, stopped);
            if !stopped {
                self.shared.stats.lock().unwrap_or_else(|error| error.into_inner()).error += 1;
                let limited = error.downcast_ref::<crate::api::ApiStatusError>()
                    .and_then(|status| status.quota_limits.as_ref())
                    .is_some_and(crate::quota_state::Limits::blocks_until_reset);
                if !limited {
                    self.record_failed_call(index);
                }
            }
        }
        result
    }

    fn record_failed_call(&self, index: usize) {
        if let Err(error) = journal_event(&self.shared.rt, &self.shared.run_id, &self.shared.journal, json!({"type":"failed","index":index})) {
            crate::skills::debug_log_at("WARN", &format!("workflow journal failed-append failed: {error}"));
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_agent(&self, index: usize, cached: Option<Entry>, prompt: String, opts: Value, input: Value, key: String, cancelled: &Arc<AtomicBool>) -> Result<Value> {
        if let Some(entry) = cached {
            let text = match &entry.output { Value::String(value) => value.clone(), value => value.to_string() };
            let boundary = if Some(entry.boundary) != self.shared.rt.journal_boundary_version() {
                let rt = self.shared.rt.clone();
                let messages = entry.messages.clone();
                let report = text.clone();
                let review_cancel = cancelled.clone();
                let review_tx = self.shared.tx.clone();
                let (sender, receiver) = tokio::sync::oneshot::channel();
                let thread = std::thread::spawn(move || {
                    let reviewed = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                        Ok(runtime) => runtime.block_on(async {
                            tokio::select! {
                                biased;
                                _ = wait_for_cancellation(&rt, &review_cancel) => Err(anyhow!("Workflow cancelled")),
                                result = review_for_delivery(&rt, messages, report, &review_tx) => result,
                            }
                        }),
                        Err(error) => Err(error.into()),
                    };
                    let _ = sender.send(reviewed);
                });
                let reviewed = receiver.await.context("Cached workflow safety review terminated unexpectedly");
                thread.join().map_err(|_| anyhow!("Cached workflow safety review panicked"))?;
                match reviewed? {
                    Ok(boundary) => boundary,
                    Err(error) => {
                        if cancelled.load(Ordering::SeqCst) { return Err(error); }
                        *self.shared.failure.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!("Cached workflow safety review failed: {error}"));
                        self.shared.cancel.store(true, Ordering::SeqCst);
                        return Err(error);
                    }
                }
            } else { entry.boundary };
            if cancelled.load(Ordering::SeqCst) || self.shared.cancel.load(Ordering::SeqCst) { bail!("Workflow cancelled"); }
            if !self.shared.rt.journal_deliver_ephemeral_agent_report(Some(boundary), "resumed workflow agent report", &text)? { bail!("Safety context changed before cached report delivery"); }
            self.shared.stats.lock().unwrap_or_else(|e| e.into_inner()).returned(&entry.output);
            self.shared.progress.done(index, None);
            return Ok(entry.output);
        }
        tokio::select! {
            biased;
            _ = wait_for_cancellation(&self.shared.rt, cancelled) => bail!("Workflow cancelled"),
            _ = self.shared.limit_wait.when_clear() => {}
        }
        let original = Arc::new((prompt, opts));
        let mut arguments = original.clone();
        let attempts = loop {
            let attempt = execute_attempts(&self.shared.progress, index,
                || cancelled.load(Ordering::SeqCst) || self.shared.cancel.load(Ordering::SeqCst) || self.shared.rt.abort.load(Ordering::SeqCst),
                |number, control| self.execute_attempt(index, number, arguments.clone(), cancelled, control),
            ).await;
            let limits = attempt.as_ref().err()
                .and_then(|error| error.downcast_ref::<crate::api::ApiStatusError>())
                .and_then(|status| status.quota_limits.clone());
            let Some(limits) = limits else { break attempt };
            let error = attempt.err().unwrap_or_else(|| anyhow!("usage limit"));
            let ended = match self.shared.limit_wait.join(&limits, crate::rate_limits::current().daily_cap_paused) {
                limit_wait::Join::Aborted => bail!("Workflow aborted"),
                limit_wait::Join::Declined(None) => break Err(error),
                limit_wait::Join::Declined(Some(note)) => {
                    let message = format!("{note}: {error}");
                    break Err(error.context(message));
                }
                limit_wait::Join::Waiting(ended) => ended,
            };
            self.shared.progress.retry(index);
            let outcome = tokio::select! {
                biased;
                _ = wait_for_cancellation(&self.shared.rt, cancelled) => bail!("Workflow cancelled"),
                outcome = limit_wait::wait_ended(ended) => outcome,
            };
            match outcome {
                limit_wait::Ended::Aborted => bail!("Workflow aborted"),
                limit_wait::Ended::Revoked => {
                    let message = format!("{}: {error}", limit_wait::WAIT_TURNED_OFF);
                    break Err(error.context(message));
                }
                limit_wait::Ended::Resumed => arguments = Arc::new(rerun_arguments(&original)),
            }
        };
        let result = match attempts {
            Ok(result) => result,
            Err(error) => {
                if let Some(stop) = error.downcast_ref::<crate::agent::RefusalStop>() {
                    let can_launch = self.shared.rt.enabled_tools.iter().any(|name| matches!(name.as_str(), "Agent" | "Task"));
                    let details = Some(&stop.details).filter(|details| !details.is_null());
                    let note = crate::refusal_fallback::agent_stop_note(&stop.refusing_model, details, can_launch);
                    *self.shared.refused_note.lock().unwrap_or_else(|e| e.into_inner()) = Some(note);
                }
                return Err(error);
            }
        };
        let Some(crate::workflow_agent_bridge::AgentRun { output, boundary, messages, agent_id, tokens, tool_uses }) = result
        else {
            self.record_failed_call(index);
            return Ok(Value::Null);
        };
        self.shared.ensure_conversation()?;
        if cancelled.load(Ordering::SeqCst) || self.shared.cancel.load(Ordering::SeqCst) { bail!("Workflow cancelled"); }
        let entry = Entry { key: key.clone(), output: output.clone(), boundary, messages: messages.clone() };
        let record = json!({"type":"agent", "index": index, "input": input, "result": output, "messages": messages});
        let journaled = journal_agent(&self.shared.rt, &self.shared.run_id, &self.shared.journal, record, &key, &agent_id, &output, &self.shared.conversation_id);
        if let Err(error) = journaled {
            *self.shared.failure.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!("Could not write workflow journal: {error}"));
            self.shared.cancel.store(true, Ordering::SeqCst);
            return Err(error);
        }
        let mut entries = self.shared.entries.lock().map_err(|_| anyhow!("workflow journal lock poisoned"))?;
        if entries.len() <= index { entries.resize(index + 1, None); }
        entries[index] = Some(entry);
        drop(entries);
        self.shared.stats.lock().unwrap_or_else(|error| error.into_inner()).returned(&output);
        self.shared.progress.done(index, Some((tokens, tool_uses)));
        Ok(output)
    }

    async fn execute_attempt(
        &self,
        index: usize,
        number: u8,
        arguments: Arc<(String, Value)>,
        cancelled: &Arc<AtomicBool>,
        control: Arc<progress::Attempt>,
    ) -> Result<crate::workflow_agent_bridge::AgentRun> {
        let scope = self.shared.rt.api.request_scope()?;
        if scope.session_id() != self.shared.conversation_id {
            bail!("Workflow conversation identity changed");
        }
        let acquire = self.shared.slots.clone().acquire_owned();
        tokio::pin!(acquire);
        let mut interval = tokio::time::interval(std::time::Duration::from_millis(50));
        let permit = loop {
            tokio::select! {
                permit = &mut acquire => break permit.context("workflow concurrency limiter closed")?,
                _ = interval.tick() => if cancelled.load(Ordering::SeqCst) || self.shared.cancel.load(Ordering::SeqCst) || self.shared.rt.abort.load(Ordering::SeqCst) { bail!("Workflow cancelled"); },
            }
        };
        self.shared.ensure_conversation()?;
        if cancelled.load(Ordering::SeqCst) || self.shared.cancel.load(Ordering::SeqCst) || self.shared.rt.abort.load(Ordering::SeqCst) { bail!("Workflow cancelled"); }
        if let Some(total) = self.shared.budget.total.filter(|total| *total > 0) {
            let used = spent(&self.shared.rt, &self.shared.budget);
            if used >= total {
                bail!("Workflow token budget exceeded ({} / {} output tokens). Stopping further agent() calls. In-flight agents will complete; their results are preserved.", grouped(used), grouped(total));
            }
        }
        let rt = self.shared.rt.clone();
        let tx = self.shared.tx.clone();
        let cancel = crate::workflow_agent_bridge::Cancellation {
            invocation: cancelled.clone(), workflow: self.shared.cancel.clone(), attempt: control,
        };
        let tool_use_id = self.shared.tool_use_id.clone();
        let generation = self.shared.generation;
        let run_id = self.shared.run_id.clone();
        let progress = self.shared.progress.clone();
        let shared = self.shared.clone();
        let note_swap: crate::workflow_agent_bridge::SwapNote = Arc::new(move |label: &str, requested: &str, using: &str| shared.note_model_swap(label, requested, using));
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let thread = agent_thread(move || {
            let _permit = permit;
            let result = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(runtime) => runtime.block_on(crate::workflow_agent_bridge::execute(rt, &arguments.0, &arguments.1, &tool_use_id, tx, cancel, scope, generation, &run_id, index, number, &progress, note_swap)),
                Err(error) => Err(error.into()),
            };
            let _ = sender.send(result);
        })?;
        let received = receiver.await.context("workflow agent terminated unexpectedly");
        thread.join().map_err(|_| anyhow!("Workflow agent thread panicked"))?;
        received?
    }
}

fn agent_thread<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<std::thread::JoinHandle<T>> {
    std::thread::Builder::new().stack_size(crate::workflow_js::RUN_STACK).spawn(work).context("starting a workflow agent thread")
}

async fn execute_attempts<T, F: Future<Output = Result<T>>>(
    tracker: &progress::Tracker,
    index: usize,
    cancelled: impl Fn() -> bool,
    mut execute: impl FnMut(u8, Arc<progress::Attempt>) -> F,
) -> Result<Option<T>> {
    let mut number = 1;
    loop {
        let control = Arc::new(progress::Attempt::default());
        let result = execute(number, control.clone()).await;
        let action = control.settle();
        if cancelled() { bail!("Workflow cancelled"); }
        match action {
            Some(progress::AgentAction::Skip) => {
                tracker.skip(index);
                return Ok(None);
            }
            Some(progress::AgentAction::Retry) if number < progress::MAX_AGENT_ATTEMPTS => {
                tracker.retry(index);
                number += 1;
            }
            Some(progress::AgentAction::Retry) => bail!("agent abandoned: user requested retry on all {number} attempts"),
            None => return result.map(Some),
        }
    }
}

pub async fn launch(rt: &Arc<Runtime>, input: &Value, tool_use_id: &str, tx: &UnboundedSender<AgentEvent>) -> ToolOutput {
    match start(rt, input, tool_use_id, tx).await { Ok(output) => output, Err(error) => ToolOutput::err(error.to_string()) }
}

pub(crate) fn valid_run_id(id: &str) -> bool {
    id.strip_prefix("wf_").is_some_and(|tail| tail.len() >= 6
        && tail.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'))
}

fn check_resume_journal(run_id: &str, text: &str) -> Result<()> {
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let entry: JournalLine = serde_json::from_str(line).map_err(|_| anyhow!("A line of the journal of workflow run {run_id} cannot be read, so this session cannot tell whether the run hides its script and will not resume it. Start a new run without resumeFromRunId; it runs again the agents this run had finished."))?;
        if entry.kind.as_str() == Some("launched") && entry.hidden_script.0 {
            bail!("This workflow run hides its script, and this process has no record of starting it, so it will not resume it. Start a new run without resumeFromRunId.");
        }
    }
    Ok(())
}

async fn start(rt: &Arc<Runtime>, input: &Value, tool_use_id: &str, tx: &UnboundedSender<AgentEvent>) -> Result<ToolOutput> {
    let conversation_id = rt.current_conversation_id()?;
    let generation = rt.journal_boundary_version().ok_or_else(|| anyhow!("Safety context unavailable for workflow"))?.0;
    if name_only() {
        let refused: Vec<&str> = ["script", "scriptPath", "resumeFromRunId", "remote"]
            .into_iter()
            .filter(|key| truthy(input.get(*key)))
            .collect();
        if !refused.is_empty() {
            bail!("This session restricts the Workflow tool to named workflows (CLAUDE_WORKFLOW_NAME_ONLY is set). Not allowed here: {}. Invoke as {{name, args}} only.", refused.join(", "));
        }
    }
    if let Some(resume) = input.get("resumeFromRunId").and_then(Value::as_str) {
        if let Some(refusal) = resume_collision(&rt.owner_session_id, resume) {
            bail!("{refusal}");
        }
        if valid_run_id(resume) {
            let journal_path = crate::config::project_dir(&rt.cwd()).join(&conversation_id).join("subagents").join("workflows").join(resume).join("journal.jsonl");
            read_resume_journal(&journal_path, resume)?;
        }
    }
    let source = resolve(rt, input, tool_use_id, &rt.abort, tx, generation).await?;
    if source.len() > 524_288 { bail!("Workflow script exceeds the size limit"); }
    if source.chars().any(|c| matches!(c, '\u{0}'..='\u{8}' | '\u{b}'..='\u{1f}' | '\u{7f}'..='\u{9f}')) {
        let file = match input.get("scriptPath").and_then(Value::as_str).filter(|path| !path.is_empty()) {
            Some(path) => format!("Workflow script file {path}"),
            None => format!("The file of workflow \"{}\"", input.get("name").and_then(Value::as_str).unwrap_or_default()),
        };
        bail!("{file} contains a control character that an approval prompt cannot show, such as an escape byte or a carriage return that is not part of a CRLF line ending. Remove it from the file and try again.");
    }
    const RETRY: &str = "\nLoad the `workflow-authoring` skill for the script reference if you have not, fix the script, and retry.";
    if let Err(error) = crate::workflow_parse::check(&source) {
        bail!("Invalid workflow script: {}{RETRY}", crate::workflow_parse::report(&source, &error));
    }
    let meta = crate::workflow_metadata::parse(&source).map_err(|error| anyhow!("Invalid workflow script: {error}{RETRY}"))?;
    // Only an inline script is checked: a saved or file script is the user's.
    let inline = input.get("scriptPath").and_then(Value::as_str).is_none_or(str::is_empty)
        && input.get("script").and_then(Value::as_str).is_some_and(|s| !s.is_empty());
    if inline && crate::workflow_metadata::reads_clock(&source) {
        bail!("Workflow scripts must be deterministic: Date.now()/Math.random()/new Date() are unavailable (breaks resume). Stamp results after the workflow returns, or pass timestamps via args.{RETRY}");
    }
    let name = meta["name"].as_str().ok_or_else(|| anyhow!("Workflow metadata must have a name"))?.to_string();
    let description = meta["description"].as_str().ok_or_else(|| anyhow!("Workflow metadata must have a description"))?.to_string();
    let run_id = input.get("resumeFromRunId").and_then(Value::as_str).map(str::to_owned).unwrap_or_else(|| {
        let id = uuid::Uuid::new_v4().to_string();
        format!("wf_{}", &id[..12])
    });
    if !valid_run_id(&run_id) {
        bail!("Invalid workflow run ID");
    }
    let task_id = format!("w{}", &crate::tools::monitor::task_id()[1..]);
    let body = match crate::workflow_js::compile(&source, rt.abort.clone()).await? {
        Ok(body) => body,
        Err(error) => {
            let content = format!("Workflow script has a syntax error and was not launched:\n{error}{RETRY}");
            let mut output = ToolOutput::err_bare(content);
            output.result = Some(json!({"status": "async_launched", "taskId": task_id, "taskType": "local_workflow", "workflowName": name, "runId": run_id, "summary": description, "error": format!("{error}{RETRY}")}));
            return Ok(output);
        }
    };
    if rt.current_conversation_id()? != conversation_id
        || rt.journal_boundary_version().map(|(current, _)| current) != Some(generation)
    {
        bail!("Workflow conversation or safety context changed");
    }
    let mut registry = registry().lock().map_err(|_| anyhow!("workflow registry lock poisoned"))?;
    let key = (rt.owner_session_id.clone(), run_id.clone());
    if let Some(run) = registry.get(&key).filter(|run| run.active) {
        let task = &run.task_id;
        bail!("Workflow {run_id} is still running (task {task}). Stop it first with TaskStop({{taskId: \"{task}\"}}) before resuming.");
    }
    if input.get("resumeFromRunId").is_some() {
        drop_paused_notices(&rt.owner_session_id, &run_id);
    }
    let session_dir = crate::config::project_dir(&rt.cwd()).join(&conversation_id);
    let base = session_dir.join("workflows");
    let script_dir = base.join("scripts");
    let subagents_dir = session_dir.join("subagents");
    let transcript_root = subagents_dir.join("workflows");
    let transcript_dir = transcript_root.join(&run_id);
    private_directory(&base)?;
    private_directory(&script_dir)?;
    shared_directory(&subagents_dir)?;
    private_directory(&transcript_root)?;
    let run_dir = run_folder(&transcript_dir)?;
    private_directory(&run_dir)?;
    let safe_name: String = name.chars().take(64).map(|ch| if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' { ch } else { '-' }).collect();
    let script_name = if input.get("resumeFromRunId").is_some() { format!("{safe_name}-{run_id}-{task_id}.js") } else { format!("{safe_name}-{run_id}.js") };
    let script_path = script_dir.join(&script_name);
    let journal_path = run_dir.join("journal.jsonl");
    let saved = if input.get("resumeFromRunId").is_some() {
        load_journal(&read_resume_journal(&journal_path, &run_id)?)
    } else { Saved::default() };
    let mut script_file = private_file(&script_path, false, false, true)?;
    script_file.write_all(source.as_bytes())?;
    let sequence = saved.lines;
    let previous = registry.get(&key)
        .filter(|run| input.get("resumeFromRunId").is_some() && run.progress.session == conversation_id)
        .map_or(saved.entries, |run| run.entries.clone());
    let replay = ReplayTally { recorded: previous.iter().flatten().count(), ..ReplayTally::default() };
    let journal_file = private_file(&journal_path, false, true, sequence == 0)?;
    let journal = Mutex::new(Journal { file: journal_file, sequence });
    if sequence == 0 {
        journal_event(rt, &run_id, &journal, json!({"type":"start"}))?;
    }
    let task_dir = rt.create_tasks_dir()?;
    shared_directory(&task_dir)?;
    let output_path = crate::platform::canonicalize(&task_dir)?.join(format!("{task_id}.output"));
    let output = private_file(&output_path, false, false, true)?;
    let cancel = Arc::new(AtomicBool::new(false));
    let paused = Arc::new(AtomicBool::new(false));
    let by_user = Arc::new(AtomicBool::new(false));
    let ended = Arc::new(Ended::new());
    let progress = Arc::new(progress::Tracker::new(&conversation_id, meta.get("phases").and_then(Value::as_array).map(Vec::as_slice)));
    let target = Arc::new(ResumeTarget { script: script_path.clone(), args: input.get("args").cloned(),
        source: save::Source::new(&task_id, script_name, &source) });
    registry.insert(key.clone(), Run { cancel: cancel.clone(), active: true, entries: previous.clone(), description: description.clone(), name: name.clone(), ended: ended.clone(), task_id: task_id.clone(), paused: paused.clone(), by_user: by_user.clone(), progress: progress.clone(), resume_target: Some(target.clone()) });
    registry.insert((rt.owner_session_id.clone(), task_id.clone()), Run { cancel: cancel.clone(), active: true, entries: Vec::new(), description: description.clone(), name: name.clone(), ended: ended.clone(), task_id: task_id.clone(), paused: paused.clone(), by_user: by_user.clone(), progress: progress.clone(), resume_target: None });
    drop(registry);
    let shared = Arc::new_cyclic(|weak| Shared { rt: rt.clone(), conversation_id, generation, tx: tx.clone(), tool_use_id: tool_use_id.to_string(), cancel, run_id: run_id.clone(), journal, output: Mutex::new(output), failure: Mutex::new(None), logs: Mutex::new(String::new()), failures: Mutex::new(String::new()), delivery_boundary: Mutex::new(None), entries: Mutex::new(previous), slots: Arc::new(Semaphore::new(agent_cap())), budget: turn_budget(rt), stats: Mutex::new(Stats::default()), progress, started: std::time::Instant::now(), failed_before: saved.failed, started_before: saved.started, replay: Mutex::new(replay), refused_note: Mutex::new(None), model_swaps: Mutex::new(Default::default()), limit_wait: limit_wait::LimitWait::new(Arc::new(WaitHost { shared: weak.clone() })) });
    let running = rt.task_started(TaskInfo { task_id: task_id.clone(), run_id: run_id.clone(), description: description.clone(), task_type: "local_workflow".into(), subagent_type: None });
    let _ = tx.send(AgentEvent::BackgroundTasksChanged { tasks: running.iter().map(TaskInfo::json).collect() });
    let _ = tx.send(AgentEvent::RawSystem(json!({"type":"system","subtype":"task_started","task_id":task_id,"run_id":run_id,"tool_use_id":tool_use_id,"task_type":"local_workflow","workflow_name":name,"description":description,"prompt":source,"uuid":uuid::Uuid::new_v4().to_string(),"session_id":shared.conversation_id})));
    let initial_boundary = rt.journal_boundary_version();
    let thread_shared = shared.clone();
    let thread_task = task_id.clone();
    let thread_run = run_id.clone();
    let thread_name = description.clone();
    let thread_transcripts = transcript_dir.clone();
    let thread_output = output_path.clone();
    let workflow_name = name.clone();
    let started_ms = history::now_ms();
    std::thread::Builder::new().stack_size(crate::workflow_js::RUN_STACK).spawn(move || {
        let result = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(runtime) => runtime.block_on(async {
                match crate::workflow_js::execute(&body, target.args.clone(), thread_shared.budget.total, Arc::new(Host { shared: thread_shared.clone(), depth: 0, phase: Mutex::new(None) }), thread_shared.cancel.clone()).await {
                    Ok(value) => deliver_final(&thread_shared, value, initial_boundary).await,
                    Err(error) if !thread_shared.cancel.load(Ordering::SeqCst) && !thread_shared.rt.abort.load(Ordering::SeqCst) => {
                        deliver_final(&thread_shared, Some(json!(error.to_string())), initial_boundary).await?;
                        Err(error)
                    }
                    Err(error) => Err(error),
                }
            }),
            Err(error) => Err(error.into()),
        };
        let entries = thread_shared.entries.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let cancelled = close_run(&thread_shared.rt.owner_session_id, &thread_run, &thread_task, &thread_shared.cancel, &thread_shared.rt.abort, entries);
        thread_shared.progress.seal(cancelled);
        let ((total_tokens, tool_uses), skipped) = thread_shared.progress.read(|rows| (rows.usage(), rows.skipped()));
        let script_text = target.script.to_string_lossy();
        let stats = thread_shared.stats.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let agent_count = thread_shared.replay.lock().unwrap_or_else(|e| e.into_inner()).calls;
        let save_history = |status: &str| {
            if !thread_shared.rt.session_persistence {
                return;
            }
            let row = history::Snapshot {
                run_id: thread_run.clone(),
                task_id: thread_task.clone(),
                workflow_name: Some(workflow_name.chars().take(512).collect()),
                summary: thread_name.chars().take(2048).collect(),
                status: status.into(),
                start_time: started_ms,
                duration_ms: thread_shared.started.elapsed().as_millis() as u64,
                agent_count,
                total_tokens,
                progress: thread_shared.progress.read(Clone::clone),
                script: Some(target.source.clone()),
            };
            // A resume may have replaced this task after the run was closed.
            // Hold its registry slot through publication so old state cannot
            // overwrite the replacement's terminal summary.
            let registry = self::registry().lock().unwrap_or_else(|error| error.into_inner());
            if registry.get(&key).is_none_or(|run| run.task_id != thread_task) {
                return;
            }
            if let Err(error) = history::publish(&base, &row) {
                crate::skills::debug_log_at("WARN", &format!("Could not save workflow history: {error}"));
            }
        };
        if cancelled && carry::take_carried(&thread_task) {
            save_history("killed");
            crate::tools::monitor::emit_task_end(&thread_shared.rt, &thread_shared.conversation_id, &thread_task, &thread_run, &thread_shared.tool_use_id, &thread_output, "paused", "paused", &format!("Task \"{thread_name}\" was paused by the user"));
            ended.finish("paused");
            return;
        }
        if cancelled && paused.load(Ordering::SeqCst) {
            let summary = format!("Task \"{thread_name}\" was paused by the user");
            let recovery = format!(
                "Its finished agent calls are saved. Only if the user asks you to resume it, call: {}",
                resume_call(&script_text, &thread_run, target.args.as_ref())
            );
            let note = format!(
                "<task-notification>\n<task-id>{}</task-id>\n<summary>{}</summary>\n<note>It is not running, and no result follows until it is resumed. The user can resume it from /workflows.</note>\n<recovery>{}</recovery>\n</task-notification>",
                crate::agent::escape_agent_message(&thread_task),
                crate::agent::escape_agent_message(&crate::tools::monitor::clipped_notice(&summary)),
                crate::agent::escape_agent_message(&recovery),
            );
            hold_paused_notice(&thread_shared.rt.owner_session_id, &thread_run, note);
            save_history("killed");
            crate::tools::monitor::emit_task_end(&thread_shared.rt, &thread_shared.conversation_id, &thread_task, &thread_run, &thread_shared.tool_use_id, &thread_output, "paused", "paused", &summary);
            ended.finish("paused");
            return;
        }
        let (mut status, mut report) = match result {
            Ok(value) if !cancelled => ("completed", value.map(|value| value.to_string())),
            Ok(_) => ("stopped", Some("Workflow cancelled".to_string())),
            Err(_) if cancelled => ("stopped", Some("Workflow cancelled".to_string())),
            Err(error) => ("failed", Some(error.to_string())),
        };
        let failure = thread_shared.failure.lock().unwrap_or_else(|e| e.into_inner()).take();
        let mut delivery_boundary = thread_shared.delivery_boundary.lock().unwrap_or_else(|e| e.into_inner()).take();
        if failure.is_some() {
            status = "failed";
            delivery_boundary = None;
        }
        if delivery_boundary.is_none() && status != "stopped" {
            report = Some("Workflow failed before a safe result could be delivered.".to_string());
        }
        if status == "completed" && delivery_boundary.is_some() {
            let mut record = json!({"summary": thread_name, "agentCount": agent_count});
            if let Some(value) = report.as_ref().and_then(|text| crate::workflow_js::read_deep(text.as_bytes()).ok()) {
                record["result"] = value;
            }
            if append(&thread_shared.output, &serde_json::to_string_pretty(&record).unwrap_or_default()).is_err() {
                status = "failed";
                report = Some("Could not write workflow status.".into());
            }
        }
        let summary = match (status, &report) {
            ("failed", Some(error)) => format!("Dynamic workflow \"{thread_name}\" failed: {error}"),
            _ => format!("Dynamic workflow \"{thread_name}\" {status}"),
        };
        let transcripts_text = thread_transcripts.to_string_lossy().to_string();
        let args_suffix = target.args.as_ref().map(|args| format!(", args: {args}")).unwrap_or_default();
        let recovery = if status == "completed" {
            String::new()
        } else {
            format!(
                "\n<recovery>{}</recovery>",
                crate::agent::escape_agent_message(&format!(
                    "To resume after editing the script, call: Workflow({{scriptPath: '{script_text}', resumeFromRunId: '{thread_run}'{args_suffix}}})\nAgent transcripts: {transcripts_text}"
                ))
            )
        };
        let result = match (status, &report) {
            // Past 8000 characters the result is cut, pointing at the output file.
            ("completed", Some(value)) => {
                let total = value.chars().count();
                let shown = if total > 8000 {
                    let head: String = value.chars().take(8000).collect();
                    format!("{head}\n... (truncated {} chars, full result in {})", total - 8000, thread_output.display())
                } else { value.clone() };
                format!("\n<result>{}</result>", crate::agent::escape_agent_message(&shown))
            }
            _ => String::new(),
        };
        let mut lines: Vec<String> = thread_shared.replay.lock().unwrap_or_else(|e| e.into_inner()).summary().into_iter().collect();
        if status == "completed" {
            lines.extend([
                format!("Per-agent results: {transcripts_text}/journal.jsonl \u{2014} one {{\"type\":\"result\",...}} line per completed agent with its full return value."),
                "If the result above is empty or unexpected, Read this file BEFORE diagnosing \u{2014} do not assume agents returned non-empty results.".to_string(),
                format!("To re-run with edited post-processing: Workflow({{scriptPath: '{script_text}', resumeFromRunId: '{thread_run}'{args_suffix}}}) \u{2014} agent() calls replay from cache up to the first one that failed or no longer matches (edited, added, removed, or in a different call order); that call and every later one run again. A call a usage limit refused usually runs again without ending reuse: finished calls after it still come from cache."),
            ]);
        }
        let diagnostics = if lines.is_empty() {
            String::new()
        } else {
            format!("\n<diagnostics>{}</diagnostics>", crate::agent::escape_agent_message(&lines.join("\n")))
        };
        let failures = thread_shared.failures.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let failures = failures.trim_end_matches('\n');
        let listed = if failures.is_empty() { String::new() } else { format!("\n<failures>{}</failures>", crate::agent::escape_agent_message(failures)) };
        let usage = stats.usage_xml(agent_count, skipped, total_tokens, tool_uses, thread_shared.started.elapsed());
        let refused = thread_shared.refused_note.lock().unwrap_or_else(|e| e.into_inner()).take().map(|note| format!("\n<note>{note}</note>")).unwrap_or_default();
        let body = format!("{recovery}{result}{diagnostics}{listed}{refused}{usage}");
        let note = format!("<task-notification>\n<task-id>{}</task-id>\n<tool-use-id>{}</tool-use-id>\n<output-file>{}</output-file>\n<status>{status}</status>\n<summary>{}</summary>{body}\n</task-notification>", crate::agent::escape_agent_message(&thread_task), crate::agent::escape_agent_message(&thread_shared.tool_use_id), crate::agent::escape_agent_message(&thread_output.to_string_lossy()), crate::agent::escape_agent_message(&summary));
        let origin = json!({"kind":"task-notification","producer":"session-task","runId":thread_run});
        match delivery_boundary {
            _ if status == "stopped" => {
                if by_user.load(Ordering::SeqCst) && crate::config::growthbook_gate("tengu_rosy_donut") {
                    let notice = user_stop_notice(&thread_task, &thread_shared.tool_use_id, &thread_name, &script_text, &thread_run, target.args.as_ref());
                    thread_shared.rt.push_notification(notice, origin);
                }
            }
            Some(boundary) if reviews_results(&thread_shared.rt) => {
                let transcripts = thread_shared.entries.lock().unwrap_or_else(|e| e.into_inner())
                    .iter().take(agent_count).filter_map(|entry| entry.as_ref().map(|entry| entry.messages.clone())).collect();
                thread_shared.rt.push_guarded_notification(note, origin, boundary, transcripts);
            }
            Some(_) => thread_shared.rt.push_notification(note, origin),
            None => thread_shared.rt.push_notification(note, origin),
        }
        let state = if status == "stopped" { "killed" } else { status };
        save_history(state);
        crate::tools::monitor::emit_task_end(&thread_shared.rt, &thread_shared.conversation_id, &thread_task, &thread_run, &thread_shared.tool_use_id, &thread_output, state, status, &summary);
        ended.finish(status);
    }).expect("starting the workflow thread");
    let path = script_path.display();
    let content = format!("Workflow launched in background. Task ID: {task_id}\nSummary: {description}\nTranscript dir: {}\nScript file: {path}\n(Edit this file with Write/Edit and re-invoke Workflow with {{scriptPath: \"{path}\"}} to iterate without resending the script.)\nRun ID: {run_id}\nTo resume after editing the script, with the same args if this run had any: Workflow({{scriptPath: \"{path}\", resumeFromRunId: \"{run_id}\"}}) \u{2014} agent() calls return cached results up to the first one that failed, no longer matches (edited, added, removed, or in a different call order) or never started. Cached results may themselves be empty: inspect journal.jsonl before assuming there is something to recover.\n\nYou will be notified when it completes. Use /workflows to watch live progress.", transcript_dir.display());
    let mut result = ToolOutput::ok(content);
    result.result = Some(json!({"status":"async_launched","taskId":task_id,"taskType":"local_workflow","workflowName":name,"runId":run_id,"summary":description,"transcriptDir":transcript_dir,"scriptPath":script_path}));
    Ok(result)
}

#[cfg(test)]
pub(crate) fn with_ended_panel_run(rt: &Runtime, run_id: &str, task_id: &str, status: &'static str, check: impl FnOnce()) {
    let owner = &rt.owner_session_id;
    let (cancel, ended) = stop_wait_tests::open_run(owner, run_id, task_id);
    close_run(owner, run_id, task_id, &cancel, &AtomicBool::new(false), Vec::new());
    ended.finish(status);
    check();
    registry().lock().unwrap().remove(&(owner.clone(), run_id.into()));
}

#[cfg(test)]
mod stop_wait_tests {
    use super::*;

    #[tokio::test]
    async fn retry_waits_for_settlement_and_skip_leaves_other_calls_running() {
        use progress::{AgentAction, State};
        let tracker = progress::Tracker::new("fixture", None);
        tracker.queue(0, None, &json!({"label":"Review"}));
        tracker.queue(1, None, &json!({"label":"Sibling"}));
        let sibling = Arc::new(progress::Attempt::default());
        tracker.started(1, "sibling", sibling.clone());
        let mut ids = Vec::<String>::new();
        let result = execute_attempts(&tracker, 0, || false, |number, control| {
            let id = format!("attempt-{number}");
            if let Some(old) = ids.last() {
                assert!(!tracker.request(0, old, AgentAction::Retry));
            }
            tracker.started(0, &id, control);
            assert!(tracker.request(0, &id, if number == 1 { AgentAction::Retry } else { AgentAction::Skip }));
            assert!(!sibling.abort.load(Ordering::SeqCst));
            ids.push(id);
            std::future::ready(Err::<String, _>(anyhow!("attempt stopped")))
        }).await.unwrap();
        assert_eq!(ids, ["attempt-1", "attempt-2"]);
        assert_eq!(result, None);
        tracker.read(|rows| {
            assert_eq!(rows.agents[&0].state, State::Stopped);
            assert_eq!(rows.agents[&1].state, State::Running);
        });
        tracker.queue(2, None, &json!({"label":"Stopped with run"}));
        tracker.failed(2, true);
        let stats = Stats::default();
        let usage = tracker.read(|rows| {
            let (tokens, calls) = rows.usage();
            stats.usage_xml(3, rows.skipped(), tokens, calls, std::time::Duration::ZERO)
        });
        assert!(usage.contains("<agents_done>0</agents_done><agents_error>0</agents_error><agents_skipped>1</agents_skipped><agents_empty_result>0</agents_empty_result>"));
    }

    #[tokio::test]
    async fn retry_has_a_bound_and_parent_cancellation_wins_over_retry() {
        use progress::AgentAction;
        let tracker = progress::Tracker::new("fixture", None);
        tracker.queue(0, None, &json!({}));
        let mut attempts = 0;
        let error = execute_attempts(&tracker, 0, || false, |number, control| {
            attempts = number;
            let id = format!("attempt-{number}");
            tracker.started(0, &id, control);
            assert!(tracker.request(0, &id, AgentAction::Retry));
            std::future::ready(Err::<String, _>(anyhow!("attempt stopped")))
        }).await.unwrap_err();
        assert_eq!(attempts, 6);
        assert!(error.to_string().contains("all 6 attempts"));

        tracker.queue(1, None, &json!({}));
        let cancel = AtomicBool::new(false);
        let error = execute_attempts(&tracker, 1, || cancel.load(Ordering::SeqCst), |number, control| {
            assert_eq!(number, 1);
            tracker.started(1, "interrupted", control);
            assert!(tracker.request(1, "interrupted", AgentAction::Retry));
            cancel.store(true, Ordering::SeqCst);
            std::future::ready(Err::<String, _>(anyhow!("attempt stopped")))
        }).await.unwrap_err();
        assert_eq!(error.to_string(), "Workflow cancelled");
    }

    pub(super) fn open_run(session: &str, run_id: &str, task_id: &str) -> (Arc<AtomicBool>, Arc<Ended>) {
        let cancel = Arc::new(AtomicBool::new(false));
        let ended = Arc::new(Ended::new());
        let paused = Arc::new(AtomicBool::new(false));
        let by_user = Arc::new(AtomicBool::new(false));
        let mut registry = registry().lock().unwrap();
        for id in [run_id, task_id] {
            registry.insert((session.into(), id.into()), Run { cancel: cancel.clone(), active: true, entries: Vec::new(), description: "corpus".into(), name: "corpus".into(), ended: ended.clone(), task_id: task_id.into(), paused: paused.clone(), by_user: by_user.clone(), progress: Arc::new(progress::Tracker::new(session, None)), resume_target: (id == run_id).then(|| Arc::new(ResumeTarget { script: PathBuf::from("/fixture/owner's workflow.js"), args: Some(json!({"section":"Notes"})), source: save::Source::new(task_id, "fixture.js".into(), "") })) });
        }
        (cancel, ended)
    }

    #[test]
    fn workflow_agent_task_stop_is_scoped_to_the_main_conversation_and_current_attempt() {
        use progress::AgentAction;
        let owner = uuid::Uuid::new_v4().to_string();
        let (cancel, _) = open_run(&owner, "wf_agent_stop", "wagentstop");
        let progress = registry().lock().unwrap()[&(owner.clone(), "wagentstop".into())].progress.clone();
        for (index, id, label) in [(0, "a-review", "Review draft"), (1, "a-sibling", "Write summary")] {
            progress.queue(index, None, &json!({"label":label}));
            progress.started(index, id, Arc::new(progress::Attempt::default()));
        }
        assert!(stop_agent_in("other-owner", &owner, None, false, "a-review").is_none());
        assert!(stop_agent_in(&owner, "other-conversation", None, false, "a-review").is_none());
        assert!(stop_agent_in(&owner, &owner, None, false, "Review draft").is_none());
        let stop = |caller, id| stop_agent_in(&owner, &owner, caller, false, id);
        let refusal = stop(Some("a-subagent"), "a-review").unwrap().unwrap_err();
        assert!(refusal.to_string().contains("agent a-subagent cannot stop it."));
        assert!(progress.request(0, "a-review", AgentAction::Retry));
        let ending = stop(None, "a-review").unwrap().unwrap_err();
        assert!(ending.to_string().contains("the retry has a new ID"));
        progress.retry(0);
        let retry = Arc::new(progress::Attempt::default());
        progress.started(0, "a-new-review", retry.clone());
        assert!(stop(None, "a-review").is_none());
        let hint = |owner, conversation| {
            let mut message = "No task found with ID: a-review".to_string();
            append_owned_agent_stop_hint(owner, conversation, &mut message);
            message
        };
        assert_eq!(hint(&owner, &owner), "No task found with ID: a-review. Workflow agents running: a-new-review (Review draft), a-sibling (Write summary)");
        assert_eq!(hint(&owner, "other-conversation"), "No task found with ID: a-review");
        assert_eq!(hint("other-owner", &owner), "No task found with ID: a-review");
        assert_eq!(stop(None, "a-new-review").unwrap().unwrap(), ("wagentstop".into(), "Review draft".into()));
        assert_eq!(stop(None, "a-new-review").unwrap().unwrap().0, "wagentstop");
        assert_eq!(retry.settle(), Some(AgentAction::Skip));
        assert!(!cancel.load(Ordering::SeqCst));
        progress.read(|rows| assert!(rows.agents[&1].controllable()));
        for index in 2..=21 {
            progress.queue(index, None, &json!({"label":"Review `source`"}));
            progress.started(index, &format!("a-extra-{index}"), Arc::new(progress::Attempt::default()));
        }
        let capped = hint(&owner, &owner);
        assert!(capped.contains("a-extra-20 (Review 'source')"));
        assert!(!capped.contains("a-extra-21"));
        assert!(!capped.contains("a-new-review"));
        cancel.store(true, Ordering::SeqCst);
        assert!(stop(None, "a-sibling").unwrap().is_err());
        close_run(&owner, "wf_agent_stop", "wagentstop", &cancel, &AtomicBool::new(false), Vec::new());
        assert_eq!(hint(&owner, &owner), "No task found with ID: a-review");
        registry().lock().unwrap().remove(&(owner, "wf_agent_stop".into()));
    }

    #[test]
    fn resume_without_a_journal_does_not_start_the_workflow_over() {
        let path = std::env::temp_dir().join(format!("missing-workflow-{}", uuid::Uuid::new_v4())).join("journal.jsonl");
        let error = read_resume_journal(&path, "wf_missing").unwrap_err();
        assert!(error.to_string().contains("No journal found for workflow run wf_missing, so there is nothing to resume."));
        assert!(!path.exists());
    }

    #[test]
    fn resume_refuses_hidden_or_unreadable_journals() {
        for (contents, detail) in [
            (r#"{"type":"launched","hiddenScriptSha256":"proof-of-private-source"}"#, "hides its script"),
            (r#"{"type":"launched""#, "cannot be read"),
        ] {
            let error = check_resume_journal("wf_resume", contents).unwrap_err();
            assert!(error.to_string().contains(detail));
        }
        assert!(check_resume_journal("wf_resume", "{\"type\":\"launched\"}\n{\"type\":\"result\"}\n").is_ok());
    }

    #[test]
    fn another_process_resumes_from_the_journal_and_says_how_much_it_served() {
        let key = |prompt: &str| call_key(&json!({"prompt": prompt, "opts": {}})).unwrap();
        let journal = [
            json!({"type":"start","runId":"wf_carried","sequence":0}).to_string(),
            json!({"type":"truncate","index":0}).to_string(),
            json!({"type":"agent","index":0}).to_string(),
            json!({"type":"result","key":key("scan"),"agentId":"a1","result":"found 3","sessionId":"s"}).to_string(),
            json!({"type":"agent","index":1}).to_string(),
            json!({"type":"result","key":key("fix"),"agentId":"a2","result":{"ok":true},"sessionId":"s"}).to_string(),
            json!({"type":"failed","index":2}).to_string(),
        ].join("\n");
        let saved = load_journal(&journal);
        assert_eq!(saved.lines, 7);
        let entries: Vec<_> = saved.entries.iter().map(|entry| entry.as_ref().map(|entry| (entry.key.clone(), entry.output.clone(), entry.boundary))).collect();
        assert_eq!(entries, [Some((key("scan"), json!("found 3"), UNREVIEWED)), Some((key("fix"), json!({"ok":true}), UNREVIEWED))]);
        assert!(saved.failed.contains(&2));

        let mut tally = ReplayTally { recorded: 2, ..Default::default() };
        for (index, prompt) in ["scan", "fix"].iter().enumerate() {
            assert!(matches!(tally.next(&key(prompt), saved.entries[index].as_ref(), None, false), ReplayStep::Cached(_)));
        }
        assert!(matches!(tally.next("next", None, None, saved.failed.contains(&2)), ReplayStep::Truncate));
        assert_eq!(tally.summary().unwrap(), "Resume: 2 of the journal's 2 saved results served from cache. Call 3 and every call after it run fresh, not from cache: it left no saved result in the earlier run (it failed, was skipped or refused, or its result could not be saved).");
        let mut tally = ReplayTally { recorded: 1, ..Default::default() };
        assert!(matches!(tally.next("changed", saved.entries[0].as_ref(), None, false), ReplayStep::Truncate));
        assert!(tally.summary().unwrap().starts_with("Resume matched nothing: 0 of the journal's 1 saved result served from cache. Call 1 and every call after it run fresh, not from cache: it has no saved result"));
        assert_eq!(ReplayTally::default().summary(), None);

        let cut = format!("{journal}\n{}", json!({"type":"truncate","index":1}));
        assert_eq!(load_journal(&cut).entries.len(), 1);
    }

    #[test]
    fn resume_retries_interrupted_calls_without_rerunning_finished_siblings() {
        let journal = concat!(
            "{\"type\":\"started\",\"index\":0,\"key\":\"slow\"}\n",
            "{\"type\":\"started\",\"index\":1,\"key\":\"fast\"}\n",
            "{\"type\":\"agent\",\"index\":1}\n",
            "{\"type\":\"result\",\"key\":\"fast\",\"result\":\"already done\"}\n",
        );
        let saved = load_journal(journal);
        let mut replay = ReplayTally { recorded: 1, ..Default::default() };
        assert!(matches!(replay.next("slow", None, saved.started.get(&0), false), ReplayStep::Start));
        let ReplayStep::Cached(entry) = replay.next("fast", saved.entries[1].as_ref(), saved.started.get(&1), false)
        else { panic!("the completed sibling must not run again") };
        assert_eq!(entry.output, "already done");
        assert_eq!(replay.summary().as_deref(), Some("Resume: 1 of the journal's 1 saved result served from cache."));

        for (key, started, failed) in [("edited", saved.started.get(&0), false), ("slow", None, false), ("slow", saved.started.get(&0), true)] {
            let mut replay = ReplayTally::default();
            assert!(matches!(replay.next(key, None, started, failed), ReplayStep::Truncate));
            assert!(matches!(replay.next("fast", saved.entries[1].as_ref(), saved.started.get(&1), false), ReplayStep::Start));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_run_folder_is_used_only_when_it_leads_to_the_same_run() {
        let root = std::env::temp_dir().join(format!("wf-link-{}", uuid::Uuid::new_v4()));
        let carried = root.join("parent/subagents/workflows/wf_carried");
        std::fs::create_dir_all(&carried).unwrap();
        let fork = root.join("fork/subagents/workflows");
        std::fs::create_dir_all(&fork).unwrap();
        crate::platform::symlink(&carried, fork.join("wf_carried")).unwrap();
        assert_eq!(run_folder(&fork.join("wf_carried")).unwrap(), crate::platform::canonicalize(&carried).unwrap());
        crate::platform::symlink(&carried, fork.join("wf_other")).unwrap();
        let error = run_folder(&fork.join("wf_other")).unwrap_err().to_string();
        assert!(error.contains("is a link to somewhere else, so its journal was not used"), "{error}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_run_the_user_stopped_tells_the_model_how_to_resume_it() {
        let notice = user_stop_notice("w12", "toolu_1", "Audit <docs>", "/w/audit-wf_abc123.js", "wf_abc123", Some(&json!({"n":1})));
        assert_eq!(
            notice,
            "<task-notification>\n<task-id>w12</task-id>\n<tool-use-id>toolu_1</tool-use-id>\n<status>killed</status>\n<summary>Task \"Audit &lt;docs&gt;\" was stopped by the user</summary>\n<note>No result will follow unless the user has it resumed.</note>\n<recovery>Its finished agent calls are saved. Only if the user asks you to resume it, call: Workflow({scriptPath: '/w/audit-wf_abc123.js', resumeFromRunId: 'wf_abc123', args: {\"n\":1}})</recovery>\n</task-notification>"
        );
        let session = uuid::Uuid::new_v4().to_string();
        open_run(&session, "wf_user", "wuser");
        let by_user = |registry: &Registry| registry[&(session.clone(), "wuser".to_string())].by_user.load(Ordering::SeqCst);
        assert!(!by_user(&registry().lock().unwrap()));
        assert!(stop_run(&session, "wuser").is_some());
        assert!(!by_user(&registry().lock().unwrap()), "the model's TaskStop is not the user's stop");
    }

    #[test]
    fn paused_workflow_only_reuses_its_live_session_target() {
        let session = uuid::Uuid::new_v4().to_string();
        let (cancel, _) = open_run(&session, "wf_paused", "wpaused");
        assert!(pause_run(&session, "wpaused").is_some());
        assert!(resume_target(&session, &session, "wf_paused", "wpaused").is_none());
        assert!(close_run(&session, "wf_paused", "wpaused", &cancel, &AtomicBool::new(false), Vec::new()));
        assert!(resume_target(&session, "alternate", "wf_paused", "wpaused").is_none());
        assert!(resume_target(&session, &session, "wf_paused", "wold").is_none());
        let (target, kind) = resume_target(&session, &session, "wf_paused", "wpaused").unwrap();
        assert_eq!(kind, ResumeKind::Paused);
        let prompt = resume_prompt(kind, &target.script.to_string_lossy(), "wf_paused", target.args.as_ref());
        assert!(prompt.contains("scriptPath: '/fixture/owner\\'s workflow.js', resumeFromRunId: 'wf_paused', args: {\"section\":\"Notes\"}"));
        assert!(prompt.starts_with("Resume the paused workflow by calling: Workflow({scriptPath: "), "{prompt}");
        assert!(prompt.ends_with(" \u{2014} agent() calls return cached results up to the first one that failed, no longer matches or never started."), "{prompt}");
        registry().lock().unwrap().remove(&(session, "wf_paused".into()));
    }

    #[test]
    fn stopped_and_failed_runs_resume_but_finished_and_carried_runs_do_not() {
        let session = uuid::Uuid::new_v4().to_string();
        let ended_as = |run_id: &str, task_id: &str, status: &'static str, stopped: bool| {
            let (cancel, ended) = open_run(&session, run_id, task_id);
            if stopped {
                assert!(stop_run(&session, task_id).is_some());
            }
            close_run(&session, run_id, task_id, &cancel, &AtomicBool::new(false), Vec::new());
            assert!(resume_target(&session, &session, run_id, task_id).is_none(), "a run still closing is not resumed");
            ended.finish(status);
            resume_target(&session, &session, run_id, task_id).map(|(target, kind)| resume_prompt(kind, &target.script.to_string_lossy(), run_id, target.args.as_ref()))
        };
        let tail = " \u{2014} agent() calls return cached results up to the first one that failed, no longer matches or never started.";
        let call = |run_id: &str| format!("Workflow({{scriptPath: '/fixture/owner\\'s workflow.js', resumeFromRunId: '{run_id}', args: {{\"section\":\"Notes\"}}}})");
        assert_eq!(
            ended_as("wf_stopped", "wstopped", "stopped", true).as_deref(),
            Some(format!("Resume the stopped workflow by calling: {}{tail} The user asked for this after the stop.", call("wf_stopped")).as_str()),
        );
        assert_eq!(
            ended_as("wf_failed", "wfailed", "failed", false).as_deref(),
            Some(format!("Resume the failed workflow by calling: {}{tail} If an error in its script ended it, fix the script file first.", call("wf_failed")).as_str()),
        );
        assert_eq!(ended_as("wf_done", "wdone", "completed", false), None, "a finished run has nothing left to run");
        assert_eq!(ended_as("wf_carried", "wcarried", "paused", true), None, "a run carried to another session is not paused here");
        assert!(resume_target(&session, &session, "wf_failed", "wother").is_none(), "an older attempt of the run is not resumed");
        let mut registry = registry().lock().unwrap();
        for id in ["wf_stopped", "wstopped", "wf_failed", "wfailed", "wf_done", "wdone", "wf_carried", "wcarried"] {
            registry.remove(&(session.clone(), id.into()));
        }
    }

    #[tokio::test]
    async fn a_stop_before_the_close_ends_the_run_stopped() {
        let session = uuid::Uuid::new_v4().to_string();
        let (cancel, ended) = open_run(&session, "wf_before", "wbefore");
        let stopping = stop_run(&session, "wbefore").expect("an open run accepts a stop");
        assert_eq!(stopping.ended_within(std::time::Duration::from_millis(20)).await, None, "a run still closing must not read as ended");
        assert!(close_run(&session, "wf_before", "wbefore", &cancel, &AtomicBool::new(false), Vec::new()), "the close sees the stop");
        let finisher = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(20));
            ended.finish("stopped");
        });
        assert_eq!(stopping.ended_within(std::time::Duration::from_secs(5)).await, Some("stopped"));
        finisher.join().unwrap();
        assert_eq!(stopping.ended_within(std::time::Duration::ZERO).await, Some("stopped"), "later waiters see the same end");
        assert!(stop_run(&session, "wbefore").is_none() && stop_run(&session, "wf_before").is_none(), "a closed run takes no further stop");
        registry().lock().unwrap().remove(&(session, "wf_before".into()));
    }

    #[tokio::test]
    async fn a_stop_after_the_close_is_refused_and_a_finished_run_is_not_reported_stopped() {
        let session = uuid::Uuid::new_v4().to_string();
        let (cancel, ended) = open_run(&session, "wf_after", "wafter");
        assert!(!close_run(&session, "wf_after", "wafter", &cancel, &AtomicBool::new(false), Vec::new()), "no stop arrived before the close");
        assert!(stop_run(&session, "wafter").is_none(), "a stop after the close must not claim the run");
        ended.finish("completed");
        let late = Stopping { description: "corpus".into(), ended };
        assert_eq!(late.ended_within(std::time::Duration::ZERO).await, Some("completed"), "a run that finished on its own reports its own end");
        registry().lock().unwrap().remove(&(session, "wf_after".into()));
    }

    #[test]
    fn agent_options_nested_30000_levels_are_taken_keyed_and_served_back_on_a_resume() {
        let (journal, key) = agent_thread(|| {
            let mut deep = json!("leaf");
            for _ in 0..30_000 { deep = json!({"a": deep}); }
            let opts = json!({"label": "Deep", "schema": {"type": "object", "properties": {"tree": {"type": "object", "default": deep}}}});
            let schema = crate::workflow_agent_bridge::read_schema(opts.as_object().unwrap()).expect("a deep schema is taken");
            assert_eq!(schema.as_ref(), opts.get("schema"));
            let tracker = progress::Tracker::new("fixture", None);
            tracker.queue(0, None, &opts);
            assert_eq!(tracker.read(|rows| rows.agents[&0].label.clone()), "Deep");
            let input = json!({"prompt": "scan", "opts": opts});
            let key = call_key(&input).unwrap();
            let journal = [
                json!({"type":"agent","index":0,"input":input}).to_string(),
                json!({"type":"result","key":key,"agentId":"a1","result":"found 3","sessionId":"s"}).to_string(),
            ].join("\n");
            (journal, key)
        }).unwrap().join().unwrap();
        check_resume_journal("wf_deep", &journal).expect("the deep call's line is read");
        let served = load_journal(&journal).entries.into_iter().map(|entry| entry.map(|entry| (entry.key, entry.output))).collect::<Vec<_>>();
        assert_eq!(served, [Some((key, json!("found 3")))]);
    }

    #[tokio::test]
    async fn results_are_reviewed_only_under_auto_mode_and_withheld_there_without_approval() {
        use std::net::TcpListener;
        let cwd = std::env::temp_dir().join(format!("wf-review-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut rt = Runtime::for_test(&cwd);
        rt.api = crate::api::ApiClient::feedback_test_client(format!("http://{}", listener.local_addr().unwrap()));
        let report = || vec![crate::api::Message::assistant_blocks(vec![crate::api::ContentBlock::Text { text: "found 3".into(), cache_control: None }])];
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        let current = rt.journal_boundary_version().unwrap();
        assert_eq!(review_for_delivery(&rt, report(), "found 3".into(), &tx).await.unwrap(), current);
        assert!(rx.try_recv().is_err(), "no auto-mode billing notice outside auto mode");
        assert!(listener.accept().is_err(), "no classifier request outside auto mode");

        rt.policy.lock().unwrap().mode = crate::permissions::Mode::Auto;
        let review = review_for_delivery(&rt, report(), "found 3".into(), &tx);
        let answer = async {
            let Some(AgentEvent::AutoModeNotice { reply, .. }) = rx.recv().await else { panic!("auto mode raises the gateway notice") };
            drop(reply);
        };
        let (reviewed, ()) = tokio::time::timeout(std::time::Duration::from_secs(30), async { tokio::join!(review, answer) })
            .await
            .expect("the auto-mode review settles once its notice goes unanswered");
        assert!(reviewed.is_err(), "an unreviewed result is withheld under auto mode");
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn parallel_agent_results_survive_journal_reader_close_and_resume() {
        let cwd = std::env::temp_dir().join(format!("wf-journal-{}", uuid::Uuid::new_v4()));
        private_directory(&cwd).unwrap();
        let rt = Runtime::for_test(&cwd);
        let path = cwd.join("journal.jsonl");
        let run = "wf_parallel";
        let journal = Mutex::new(Journal { file: private_file(&path, false, true, true).unwrap(), sequence: 0 });
        journal_event(&rt, run, &journal, json!({"type":"start"})).unwrap();
        let finish = |index: usize| {
            let key = format!("call-{index}");
            journal_agent(&rt, run, &journal, json!({"type":"agent","index":index}), &key,
                &format!("agent-{index}"), &json!({"answer":index}), "session").unwrap();
        };
        std::thread::scope(|scope| {
            for index in 0..4 {
                let finish = &finish;
                scope.spawn(move || finish(index));
            }
        });
        // A history read must not take ownership of the live writer's descriptor.
        let snapshot = read_resume_journal(&path, run).unwrap();
        finish(4);
        drop(journal);
        let text = read_resume_journal(&path, run).unwrap();
        assert!(text.starts_with(&snapshot));
        let saved = load_journal(&text);
        let mut replay = ReplayTally::default();
        for index in 0..5 {
            let key = format!("call-{index}");
            let ReplayStep::Cached(entry) = replay.next(&key, saved.entries[index].as_ref(), None, false)
            else { panic!("agent {index} would run again") };
            assert_eq!(entry.output, json!({"answer":index}));
        }
        std::fs::remove_dir_all(cwd).unwrap();
    }

    #[test]
    fn a_saved_script_under_the_project_folder_is_readable_but_a_stepped_path_is_not() {
        let cwd = std::env::temp_dir().join(format!("wf-own-{}", uuid::Uuid::new_v4()));
        let dir = crate::config::project_dir(&cwd);
        let script = dir.join("6a1c/workflows/scripts/pausable-wf_abc123.js");
        assert!(own_project_file(&cwd, &script));
        assert!(!own_project_file(&cwd, &dir.join("../other-project/notes.md")));
        assert!(!own_project_file(&cwd, &cwd.join("notes.md")));
        assert!(!own_project_file(&cwd, Path::new("/etc/hosts")));
    }
}

pub fn agent_cap() -> usize {
    crate::env_registry::env_int("CLAUDE_CODE_WORKFLOW_MAX_CONCURRENT_AGENTS")
        .map(|cap| cap as usize)
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()).saturating_sub(2).clamp(2, 16))
}

#[cfg(test)]
mod resume_notice_tests {
    use super::*;

    fn launch(tool_use_id: &str, task_id: &str, name: &str, run_id: &str) -> [Value; 2] {
        [
            json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": tool_use_id, "name": "Workflow", "input": {}}]}}),
            json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": tool_use_id, "content": "Workflow launched in background."}]},
                "toolUseResult": {"status": "async_launched", "taskId": task_id, "taskType": "local_workflow", "workflowName": name, "runId": run_id}}),
        ]
    }

    #[test]
    fn inherited_background_shell_is_not_announced_stopped_in_a_fork() {
        let mut rows = vec![
            json!({"type":"assistant","sessionId":"parent","message":{"content":[
                {"type":"tool_use","name":"Bash","id":"shell","input":{"command":"watch","run_in_background":true}}
            ]}}),
            json!({"type":"user","sessionId":"parent","message":{"content":[
                {"type":"tool_result","tool_use_id":"shell","content":"Command running in background with ID: b12345678."}
            ]},"toolUseResult":{"backgroundTaskId":"b12345678","stdout":"","stderr":"","interrupted":false}}),
        ];
        rows.extend(launch("toolu_1", "w11111111", "pausable", "wf_abc123-x"));
        let notices = unfinished_at_resume(&rows);
        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains("w11111111"));
        assert!(!notices[0].contains("b12345678"));
    }

    #[test]
    fn a_resumed_session_names_each_workflow_that_never_reported() {
        let mut records: Vec<Value> = Vec::new();
        records.extend(launch("toolu_1", "w11111111", "pausable", "wf_abc123-x"));
        records.extend(launch("toolu_2", "w22222222", "told", "wf_def456"));
        records.push(json!({"type": "user", "message": {"content": "<task-notification>\n<task-id>w22222222</task-id>\n<status>completed</status>\n</task-notification>"}}));
        records.extend(launch("toolu_3", "w33333333", "stopped", "wf_ghi789"));
        records.push(json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "toolu_stop", "name": "TaskStop", "input": {"task_id": "w33333333"}}]}}));
        records.push(json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "toolu_stop", "content": "stopped"}]},
            "toolUseResult": {"task_id": "w33333333", "task_type": "local_workflow"}}));
        let notices = unfinished_at_resume(&records);
        assert_eq!(notices, [format!(
            "<task-notification>\n<task-id>w11111111</task-id>\n<tool-use-id>toolu_1</tool-use-id>\n<status>stopped</status>\n<summary>Background workflow \"pausable\" (run wf_abc123-x) didn't finish before the previous session ended</summary>\n<note>No completion record was found for it in the previous session. It may have been stopped or paused (for example via the UI \u{2014} this leaves no transcript marker), or it may have been running when the previous Claude Code process exited. To pick up where it left off, relaunch with Workflow({{scriptPath, resumeFromRunId}}) using the run id from the summary and the same args, if it had any \u{2014} agent() calls return cached results up to the first one that failed, no longer matches or never started.</note>\n</task-notification>"
        )]);
        let many: Vec<Value> = (0..21).flat_map(|n| launch(&format!("toolu_{n}"), &format!("w{n:08}"), "x", "wf_abcdef")).collect();
        let aggregate = unfinished_at_resume(&many);
        assert_eq!(aggregate.len(), 1);
        assert!(aggregate[0].contains("<summary>21 background workflow tasks didn't finish before the previous session ended. First 20 task ids: w00000000,"), "{}", aggregate[0]);
        assert!(aggregate[0].contains("<task-id>__orphan_summary__:workflow</task-id>"));
    }

    #[test]
    fn a_paused_notice_is_held_until_taken_and_a_resume_drops_it() {
        let cwd = std::env::temp_dir();
        let rt = Runtime::for_test(&cwd);
        let owner = rt.owner_session_id.clone();
        hold_paused_notice(&owner, "wf_one111", "one".into());
        hold_paused_notice(&owner, "wf_two222", "two".into());
        hold_paused_notice("another session", "wf_two222", "theirs".into());
        assert!(!rt.has_pending_notification(), "a paused notice starts no turn");
        drop_paused_notices(&owner, "wf_one111");
        assert_eq!(take_paused_notices(&rt), ["two"]);
        assert!(take_paused_notices(&rt).is_empty());
        drop_paused_notices("another session", "wf_two222");
    }
}
