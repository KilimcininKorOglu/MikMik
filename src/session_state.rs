use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use serde_json::json;

struct State {
    current: &'static str,
    session_id: String,
    waiting: usize,
}

static STATE: Mutex<State> = Mutex::new(State { current: "", session_id: String::new(), waiting: 0 });

pub fn enabled() -> bool {
    crate::env_registry::env_bool("CLAUDE_CODE_EMIT_SESSION_STATE_EVENTS")
}

fn publish(state: &mut State, next: &'static str) {
    if state.current == next {
        return;
    }
    state.current = next;
    let _ = crate::output::emit(&json!({
        "type": "system",
        "subtype": "session_state_changed",
        "state": next,
        "uuid": uuid::Uuid::new_v4().to_string(),
        "session_id": state.session_id,
    }));
}

static TURNS: AtomicU64 = AtomicU64::new(0);

pub fn turn_opened() {
    TURNS.fetch_add(1, Ordering::SeqCst);
}

pub fn running(session_id: &str) {
    turn_opened();
    crate::peer::idle::note_status(false, true);
    if !enabled() {
        return;
    }
    let mut state = STATE.lock().unwrap_or_else(|error| error.into_inner());
    state.session_id = session_id.to_string();
    publish(&mut state, "running");
}

pub fn idle() {
    crate::peer::idle::note_status(true, false);
    if !enabled() {
        return;
    }
    let mut state = STATE.lock().unwrap_or_else(|error| error.into_inner());
    state.waiting = 0;
    publish(&mut state, "idle");
}

pub fn background_work(rt: &crate::tools::Runtime) -> bool {
    rt.has_pending_notification()
        || rt.observers.busy()
        || rt.running_tasks().iter().any(|task| !crate::tools::artifact_watch::ambient(&task.task_id))
}

pub fn idle_after_turn(held: impl Fn() -> bool + Send + 'static, report_idle: impl FnOnce() + Send + 'static) {
    idle_after(&TURNS, reports_running(), held, report_idle);
}

fn reports_running() -> bool {
    crate::env_registry::env_tri("CLAUDE_CODE_BG_TASKS_REPORT_RUNNING") != Some(false)
}

pub fn holds_running(rt: &crate::tools::Runtime) -> bool {
    reports_running() && background_work(rt)
}

fn idle_after(turns: &'static AtomicU64, reports_running: bool, held: impl Fn() -> bool + Send + 'static, report_idle: impl FnOnce() + Send + 'static) {
    let Some(handle) = (reports_running && held()).then(tokio::runtime::Handle::try_current).and_then(Result::ok) else {
        report_idle();
        return;
    };
    let turn = turns.load(Ordering::SeqCst);
    handle.spawn(async move {
        while turns.load(Ordering::SeqCst) == turn {
            if !held() {
                report_idle();
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    });
}

pub struct Waiting(bool);

pub fn waiting() -> Waiting {
    if !enabled() {
        return Waiting(false);
    }
    let mut state = STATE.lock().unwrap_or_else(|error| error.into_inner());
    // A prompt outside a turn (no `running` yet) has no session to speak for.
    if state.current.is_empty() {
        return Waiting(false);
    }
    state.waiting += 1;
    publish(&mut state, "requires_action");
    Waiting(true)
}

impl Drop for Waiting {
    fn drop(&mut self) {
        if !self.0 {
            return;
        }
        let mut state = STATE.lock().unwrap_or_else(|error| error.into_inner());
        state.waiting = state.waiting.saturating_sub(1);
        if state.waiting == 0 && state.current == "requires_action" {
            publish(&mut state, "running");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    async fn settle(idle: &AtomicBool) -> bool {
        for _ in 0..100 {
            if idle.load(Ordering::SeqCst) {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        false
    }

    #[tokio::test]
    async fn a_turn_with_background_agents_running_turns_idle_only_when_they_finish() {
        static TURNS: AtomicU64 = AtomicU64::new(0);
        let (work, idle) = (Arc::new(AtomicBool::new(true)), Arc::new(AtomicBool::new(false)));
        let (held, reported) = (work.clone(), idle.clone());
        idle_after(&TURNS, true, move || held.load(Ordering::SeqCst), move || reported.store(true, Ordering::SeqCst));
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        assert!(!idle.load(Ordering::SeqCst), "idle while background work runs");
        work.store(false, Ordering::SeqCst);
        assert!(settle(&idle).await, "idle once the work is done");

        let (work, idle) = (Arc::new(AtomicBool::new(true)), Arc::new(AtomicBool::new(false)));
        let (held, reported) = (work.clone(), idle.clone());
        idle_after(&TURNS, true, move || held.load(Ordering::SeqCst), move || reported.store(true, Ordering::SeqCst));
        TURNS.fetch_add(1, Ordering::SeqCst);
        work.store(false, Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!idle.load(Ordering::SeqCst), "a new turn owns the state");

        let idle = Arc::new(AtomicBool::new(false));
        let reported = idle.clone();
        idle_after(&TURNS, false, || true, move || reported.store(true, Ordering::SeqCst));
        assert!(idle.load(Ordering::SeqCst), "reported at once when background work does not hold it");
    }
}
