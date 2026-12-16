use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

use super::monitor::{emit_event_with, emit_task_end};
use super::Runtime;

pub(crate) enum Source {
    Shell { pid: u32, command: String },
    Socket { close: tokio::sync::oneshot::Sender<()> },
}

pub(crate) struct Running {
    pub source: Source,
    pub session_id: String,
    pub run_id: String,
    pub tool_use_id: String,
    pub output_path: PathBuf,
    pub description: String,
}

struct Entry {
    running: Running,
    stopped: Arc<AtomicBool>,
}

static RUNNING: LazyLock<parking_lot::Mutex<HashMap<String, Entry>>> = LazyLock::new(Default::default);

/// Monitors a synchronous subagent started, by task, with that agent's
/// runtime: they stop at its final response (`endsWithFinalResponse`).
static ENDS_WITH_OWNER: LazyLock<parking_lot::Mutex<HashMap<String, Arc<Runtime>>>> = LazyLock::new(Default::default);

pub(crate) fn end_with_owner(task_id: &str, owner: Arc<Runtime>) {
    ENDS_WITH_OWNER.lock().insert(task_id.to_string(), owner);
}

/// Stops every monitor the synchronous subagent `agent_id` started, once it
/// has given its final response.
pub(crate) fn stop_owned_by(agent_id: &str, tx: &tokio::sync::mpsc::UnboundedSender<crate::agent::AgentEvent>) {
    let owned: Vec<(String, Arc<Runtime>)> = {
        let mut owners = ENDS_WITH_OWNER.lock();
        let ids: Vec<String> = owners.iter().filter(|(_, owner)| owner.agent_task_id() == Some(agent_id)).map(|(id, _)| id.clone()).collect();
        ids.into_iter().filter_map(|id| owners.remove(&id).map(|owner| (id, owner))).collect()
    };
    for (task_id, owner) in owned {
        let _ = stop(&owner, &task_id);
        for line in owner.take_task_events() {
            let _ = tx.send(crate::agent::AgentEvent::RawSystem(line));
        }
    }
}

#[test]
fn final_response_reports_the_stopped_monitor_to_the_parent() {
    let mut rt = Runtime::for_test_session(&std::env::temp_dir());
    let agent = uuid::Uuid::new_v4().to_string();
    let scope = rt.api.request_scope().unwrap();
    rt.api.set_agent_id(agent.clone(), &scope, false).unwrap();
    let owner = Arc::new(rt);
    let id = super::monitor::task_id();
    let run_id = super::monitor::run_id();
    owner.task_started(super::TaskInfo::bash(id.clone(), run_id.clone(), "watch".into()));
    let (close, mut closed) = tokio::sync::oneshot::channel();
    register(&id, Running {
        source: Source::Socket { close }, session_id: scope.session_id().into(), run_id,
        tool_use_id: "watch".into(), output_path: PathBuf::from("watch.output"), description: "watch".into(),
    });
    end_with_owner(&id, owner);
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    stop_owned_by(&agent, &tx);
    assert_eq!(closed.try_recv(), Err(tokio::sync::oneshot::error::TryRecvError::Closed));
    let mut next = || match events.try_recv().unwrap() {
        crate::agent::AgentEvent::RawSystem(event) => event,
        _ => panic!("expected a task lifecycle event"),
    };
    assert_eq!(next()["patch"]["status"], "killed");
    let event = next();
    assert_eq!(event["status"], "stopped");
    assert_eq!(event["owned_by_subagent"], true);
    assert_eq!(event["task_id"], id);
    assert_eq!(next()["tasks"], serde_json::json!([]));
}

pub(crate) fn register(task_id: &str, running: Running) -> Arc<AtomicBool> {
    let stopped = Arc::new(AtomicBool::new(false));
    RUNNING.lock().insert(task_id.to_string(), Entry { running, stopped: stopped.clone() });
    stopped
}

pub(crate) fn running_shells(session: &str, agent: Option<&str>) -> Vec<super::bash::RunningShell> {
    let watches = RUNNING.lock();
    let owners = ENDS_WITH_OWNER.lock();
    let mut shells: Vec<_> = watches.iter().filter_map(|(id, entry)| {
        let watch = &entry.running;
        let Source::Shell { command, .. } = &watch.source else { return None };
        if watch.tool_use_id.is_empty() || watch.session_id != session
            || owners.get(id).and_then(|owner| owner.agent_task_id()) != agent {
            return None;
        }
        Some(super::bash::RunningShell {
            task_id: id.clone(),
            description: watch.description.clone(),
            command: command.clone(),
            output_path: watch.output_path.clone(),
            tool_use_id: watch.tool_use_id.clone(),
        })
    }).collect();
    shells.sort_by(|a, b| a.task_id.cmp(&b.task_id));
    shells
}

pub(crate) fn shell_command(task_id: &str) -> Option<String> {
    match &RUNNING.lock().get(task_id)?.running.source {
        Source::Shell { command, .. } => Some(command.clone()),
        Source::Socket { .. } => None,
    }
}

pub(crate) fn claim(task_id: &str) -> Option<Running> {
    let claimed = RUNNING.lock().remove(task_id).map(|entry| entry.running);
    ENDS_WITH_OWNER.lock().remove(task_id);
    claimed
}

pub(crate) struct Stopped {
    pub task_type: &'static str,
    pub command: String,
}

pub(crate) fn stop(rt: &Runtime, task_id: &str) -> Option<Stopped> {
    let running = {
        let mut watches = RUNNING.lock();
        let entry = watches.remove(task_id)?;
        entry.stopped.store(true, Ordering::SeqCst);
        // Signalled under the lock: the watch reaps its shell only after
        // taking the entry, so the group id still names this shell's group.
        #[cfg(unix)]
        if let Source::Shell { pid, .. } = &entry.running.source {
            super::bash::signal_group(*pid, libc::SIGKILL);
        }
        entry.running
    };
    ENDS_WITH_OWNER.lock().remove(task_id);
    let Running { source, session_id, run_id, tool_use_id, output_path, description } = running;
    let (task_type, command) = match source {
        Source::Shell { command, .. } => ("local_bash", command),
        Source::Socket { close } => {
            drop(close);
            emit_event_with(rt, task_id, &description, "[Monitor stopped]", None);
            ("monitor_ws", description.clone())
        }
    };
    emit_task_end(rt, &session_id, task_id, &run_id, &tool_use_id, &output_path, "killed", "stopped", &description);
    Some(Stopped { task_type, command })
}
