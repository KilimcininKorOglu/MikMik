use std::sync::Arc;

use tokio::sync::mpsc::UnboundedSender;

use super::digest;
use super::hub::{Hub, Pairing, RunEnd, State};
use crate::agent::{AgentEvent, ObserverAdmissionResult};
use crate::tools::task::{ObserverLaunch, ObserverResumeError};
use crate::tools::Runtime;

fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

pub fn schedule(hub: &Hub, pairing: &Arc<Pairing>) {
    let Some((rt, tx)) = hub.main_link() else { return };
    {
        let mut inner = lock(&pairing.inner);
        if inner.delivering {
            return;
        }
        inner.delivering = true;
    }
    let pairing = pairing.clone();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
        match runtime {
            Ok(runtime) => runtime.block_on(run(rt, tx, pairing.clone())),
            Err(error) => crate::skills::debug_log_line(&format!("[agentObserver] delivery loop: {error}")),
        }
        lock(&pairing.inner).delivering = false;
    });
}

fn strictness(mode: &str) -> u8 {
    match mode {
        "plan" => 0,
        "dontAsk" => 1,
        "default" => 2,
        "acceptEdits" => 3,
        "auto" => 4,
        "bypassPermissions" => 5,
        _ => 2,
    }
}

pub fn run_mode(arming: &str, current: &str) -> String {
    if strictness(arming) <= strictness(current) { arming.to_owned() } else { current.to_owned() }
}

async fn run(rt: Arc<Runtime>, tx: UnboundedSender<AgentEvent>, pairing: Arc<Pairing>) {
    let hub = rt.observers.clone();
    loop {
        let task_id = {
            let mut inner = lock(&pairing.inner);
            if inner.state != State::Armed || inner.buffer.is_empty() {
                inner.delivering = false;
                return;
            }
            inner.observer_task_id.clone()
        };
        let verdict = match &pairing.admission {
            Some(admission) => admission.check(&rt, &task_id).await,
            None => ObserverAdmissionResult::Deny,
        };
        let batch = {
            let mut inner = lock(&pairing.inner);
            if inner.state != State::Armed {
                inner.delivering = false;
                return;
            }
            match verdict {
                ObserverAdmissionResult::Deny => {
                    inner.state = State::Denied;
                    inner.buffer.clear();
                    inner.delivering = false;
                    return;
                }
                ObserverAdmissionResult::Error => {
                    inner.buffer.clear();
                    inner.delivering = false;
                    return;
                }
                ObserverAdmissionResult::Allow => std::mem::take(&mut inner.buffer),
            }
        };
        let delivery = digest::build(&batch, &digest::new_nonce(), &pairing.digest_options());
        match send(&rt, &tx, &pairing, delivery).await {
            Ok(()) => hub.record_delivery(&rt, &pairing),
            Err(error) => {
                crate::skills::debug_log_line(&format!("[agentObserver] delivery to {} failed (batch dropped): {error}", pairing.observer_task_id()));
                lock(&pairing.inner).delivering = false;
                return;
            }
        }
    }
}

async fn finish(wait: tokio::sync::oneshot::Receiver<RunEnd>) -> anyhow::Result<RunEnd> {
    match wait.await {
        Ok(RunEnd::Failed(message)) => Err(anyhow::anyhow!(message)),
        Ok(end) => Ok(end),
        Err(_) => Err(anyhow::anyhow!("the observer's run ended without reporting")),
    }
}

async fn send(rt: &Arc<Runtime>, tx: &UnboundedSender<AgentEvent>, pairing: &Arc<Pairing>, delivery: digest::Delivery) -> anyhow::Result<()> {
    let current = rt.policy.lock().unwrap_or_else(|error| error.into_inner()).mode.as_str().to_owned();
    let mode = run_mode(&pairing.arming_mode, &current);
    let depth = pairing.observed_task_id.as_deref()
        .and_then(|id| rt.observers.agent_link(id))
        .map_or(0, |(observed, _)| observed.depth)
        + 1;
    let first_run_done = lock(&pairing.inner).first_run_done;
    if !first_run_done {
        let wait = crate::tools::task::launch_observer(rt, tx, launch_spec(pairing, delivery, mode, depth, None))?;
        lock(&pairing.inner).first_run_done = true;
        finish(wait).await?;
        return Ok(());
    }
    let task_id = pairing.observer_task_id();
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    match crate::tools::task::deliver_observer(rt, tx, &task_id, &format!("{}@{}", pairing.observer_type, pairing.observed_name), &pairing.observer_type, &delivery, &mode) {
        Ok(wait) => {
            if matches!(finish(wait).await?, RunEnd::Stopped) {
                lock(&pairing.inner).state = State::Stopped;
            }
            Ok(())
        }
        Err(ObserverResumeError::StoppedByUser) => {
            crate::skills::debug_log_line(&format!("[agentObserver] observer {task_id} stoppedByUser on sidecar; pairing terminal (in-memory)"));
            lock(&pairing.inner).state = State::Stopped;
            Ok(())
        }
        Err(ObserverResumeError::StateLost(reason)) => {
            if pairing.state() != State::Armed {
                return Ok(());
            }
            crate::skills::debug_log_line(&format!("[agentObserver] resume failed for {task_id}; restarting fresh: {reason}"));
            lock(&pairing.inner).observer_task_id = super::hub::new_observer_id();
            let wait = crate::tools::task::launch_observer(
                rt, tx, launch_spec(pairing, delivery, mode, depth, Some(digest::lost_context_note())),
            )?;
            lock(&pairing.inner).first_run_done = true;
            finish(wait).await?;
            Ok(())
        }
        Err(ObserverResumeError::Other(error)) => Err(error),
    }
}

fn launch_spec(pairing: &Arc<Pairing>, delivery: digest::Delivery, mode: String, depth: usize, note: Option<&str>) -> ObserverLaunch {
    let framing = match note {
        Some(note) => format!("{}\n\n{note}", pairing.framing()),
        None => pairing.framing(),
    };
    ObserverLaunch {
        task_id: pairing.observer_task_id(),
        definition: pairing.definition.clone(),
        name: format!("{}@{}", pairing.observer_type, pairing.observed_name),
        framing,
        digest: delivery,
        mode,
        spawn_depth: depth,
    }
}

#[cfg(test)]
mod tests {
    use super::run_mode;

    #[test]
    fn an_observer_never_runs_broader_than_it_was_armed() {
        assert_eq!(run_mode("default", "bypassPermissions"), "default");
        assert_eq!(run_mode("bypassPermissions", "default"), "default");
        assert_eq!(run_mode("bypassPermissions", "bypassPermissions"), "bypassPermissions");
        assert_eq!(run_mode("plan", "acceptEdits"), "plan");
    }
}
