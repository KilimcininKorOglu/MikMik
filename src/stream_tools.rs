use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::tools::ToolOutput;

pub type Boxed<T> = Pin<Box<dyn Future<Output = T> + Send>>;

pub struct Call {
    pub id: String,
    pub name: String,
    pub input: Value,
    pub safe: bool,
    pub early: bool,
}

pub trait Starter: Send + Sync {
    type Checked: Send;
    fn may_start(&self, call: &Call) -> bool;
    fn check(&self, call: &Call) -> Boxed<Self::Checked>;
    fn run(&self, call: &Call, checked: &Self::Checked) -> Option<Boxed<ToolOutput>>;
    fn finished(&self, call: &Call, checked: &Self::Checked, output: &ToolOutput) -> Option<bool>;
}

enum Phase<C> {
    Queued,
    Checking(Boxed<C>),
    Running { checked: C, run: Boxed<ToolOutput>, started: Instant },
    Done { checked: C, ran: Option<(ToolOutput, Duration)>, shown: bool },
    Claimed,
}

struct Entry<C> {
    call: Call,
    phase: Phase<C>,
}

impl<C> Entry<C> {
    fn executing(&self) -> bool {
        matches!(self.phase, Phase::Checking(_) | Phase::Running { .. })
    }
}

struct State<C> {
    entries: Vec<Entry<C>>,
    seen: HashSet<String>,
    open: bool,
    held: bool,
}

pub struct Claim<C> {
    pub checked: C,
    pub run: Option<(Boxed<ToolOutput>, Instant)>,
    pub shown: bool,
}

pub struct Early<S: Starter> {
    starter: OnceLock<S>,
    state: Mutex<State<S::Checked>>,
}

impl<S: Starter> Early<S> {
    pub fn new() -> Self {
        Early {
            starter: OnceLock::new(),
            state: Mutex::new(State { entries: Vec::new(), seen: HashSet::new(), open: true, held: false }),
        }
    }

    fn state(&self) -> MutexGuard<'_, State<S::Checked>> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub fn reset(&self) {
        let mut state = self.state();
        let dropped = std::mem::take(&mut state.entries);
        state.seen.clear();
        state.open = true;
        state.held = false;
        drop(state);
        drop(dropped);
    }

    pub fn close(&self) {
        self.state().open = false;
    }

    pub(crate) fn running_ids(&self) -> Vec<String> {
        self.state().entries.iter().filter(|entry| matches!(entry.phase, Phase::Running { .. }))
            .map(|entry| entry.call.id.clone()).collect()
    }

    pub(crate) fn removed_calls(&self) -> Option<String> {
        let state = self.state();
        crate::refusal_fallback::removed_calls(state.entries.iter().filter_map(|entry| {
            matches!(entry.phase, Phase::Running { .. } | Phase::Done { ran: Some(_), .. }).then_some(entry.call.name.as_str())
        }))
    }

    pub fn cancel(&self) {
        let mut state = self.state();
        state.open = false;
        let stopped: Vec<Phase<S::Checked>> = state
            .entries
            .iter_mut()
            .filter(|entry| entry.executing())
            .map(|entry| std::mem::replace(&mut entry.phase, Phase::Claimed))
            .collect();
        drop(state);
        drop(stopped);
    }

    pub fn add(&self, call: Call, starter: impl FnOnce() -> S) {
        let starter = self.starter.get_or_init(starter);
        let mut state = self.state();
        if !state.open {
            return;
        }
        if !state.seen.insert(call.id.clone()) {
            drop(state);
            self.cancel();
            return;
        }
        state.entries.push(Entry { call, phase: Phase::Queued });
        process_queue(starter, &mut state);
    }

    pub async fn drive<F: Future>(&self, work: F) -> F::Output {
        let mut work = std::pin::pin!(work);
        std::future::poll_fn(|cx| {
            if let Poll::Ready(output) = work.as_mut().poll(cx) {
                return Poll::Ready(output);
            }
            self.poll_calls(cx);
            Poll::Pending
        })
        .await
    }

    fn poll_calls(&self, cx: &mut Context<'_>) {
        let Some(starter) = self.starter.get() else { return };
        let mut state = self.state();
        loop {
            let open = state.open;
            let mut moved = false;
            let mut ended = false;
            for entry in state.entries.iter_mut() {
                entry.phase = match std::mem::replace(&mut entry.phase, Phase::Claimed) {
                    Phase::Checking(mut check) => match check.as_mut().poll(cx) {
                        Poll::Pending => Phase::Checking(check),
                        Poll::Ready(checked) => {
                            moved = true;
                            match starter.run(&entry.call, &checked) {
                                Some(run) => Phase::Running { checked, run, started: Instant::now() },
                                None => {
                                    ended = true;
                                    Phase::Done { checked, ran: None, shown: false }
                                }
                            }
                        }
                    },
                    Phase::Running { checked, mut run, started } => match run.as_mut().poll(cx) {
                        Poll::Pending => Phase::Running { checked, run, started },
                        Poll::Ready(output) => {
                            moved = true;
                            ended = true;
                            match open.then(|| starter.finished(&entry.call, &checked, &output)) {
                                Some(None) => Phase::Claimed,
                                shown => Phase::Done { checked, ran: Some((output, started.elapsed())), shown: shown.flatten().unwrap_or(false) },
                            }
                        }
                    },
                    phase => phase,
                };
            }
            if ended {
                moved |= process_queue(starter, &mut state);
            }
            if !moved {
                break;
            }
        }
    }

    pub async fn claim(&self, id: &str) -> Option<Claim<S::Checked>> {
        let phase = {
            let mut state = self.state();
            let entry = state.entries.iter_mut().find(|entry| entry.call.id == id)?;
            std::mem::replace(&mut entry.phase, Phase::Claimed)
        };
        match phase {
            Phase::Checking(check) => {
                let checked = self.drive(check).await;
                let starter = self.starter.get()?;
                let state = self.state();
                let entry = state.entries.iter().find(|entry| entry.call.id == id)?;
                let run = starter.run(&entry.call, &checked).map(|run| (run, Instant::now()));
                Some(Claim { checked, run, shown: false })
            }
            Phase::Running { checked, run, started } => Some(Claim { checked, run: Some((run, started)), shown: false }),
            Phase::Done { checked, ran, shown } => Some(Claim {
                checked,
                // Started as long ago as the run took: its owner times the
                // run, not the wait for its turn.
                run: ran.map(|(output, took)| {
                    let started = Instant::now().checked_sub(took).unwrap_or_else(Instant::now);
                    (Box::pin(std::future::ready(output)) as Boxed<ToolOutput>, started)
                }),
                shown,
            }),
            Phase::Queued => {
                // Never started: it runs as every call does once the answer is in.
                self.state().entries.iter_mut().find(|entry| entry.call.id == id)?.phase = Phase::Queued;
                None
            }
            Phase::Claimed => None,
        }
    }

    pub fn take_finished(&self) -> Vec<(String, String, ToolOutput)> {
        self.state()
            .entries
            .iter_mut()
            .filter_map(|entry| match &mut entry.phase {
                Phase::Done { ran, .. } => ran.take().map(|(output, _)| (entry.call.id.clone(), entry.call.name.clone(), output)),
                _ => None,
            })
            .collect()
    }
}

fn can_execute<C>(entries: &[Entry<C>], safe: bool) -> bool {
    let mut executing = entries.iter().filter(|entry| entry.executing()).peekable();
    executing.peek().is_none() || safe && executing.all(|entry| entry.call.safe)
}

fn process_queue<S: Starter>(starter: &S, state: &mut State<S::Checked>) -> bool {
    if !state.open || state.held {
        return false;
    }
    let mut started = false;
    for index in 0..state.entries.len() {
        if !matches!(state.entries[index].phase, Phase::Queued) {
            continue;
        }
        let safe = state.entries[index].call.safe;
        if can_execute(&state.entries, safe) {
            let entry = &mut state.entries[index];
            if !entry.call.early || !starter.may_start(&entry.call) {
                state.held = true;
                break;
            }
            entry.phase = Phase::Checking(starter.check(&entry.call));
            started = true;
        } else if !safe {
            break;
        }
    }
    started
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;
    use tokio::sync::oneshot;

    #[derive(Clone, Default)]
    struct Fake {
        log: Arc<Mutex<Vec<String>>>,
        gates: Arc<Mutex<HashMap<String, oneshot::Receiver<()>>>>,
        refused: Arc<HashSet<String>>,
    }

    struct Logged(Arc<Mutex<Vec<String>>>, String);

    impl Drop for Logged {
        fn drop(&mut self) {
            self.0.lock().unwrap().push(format!("drop {}", self.1));
        }
    }

    impl Fake {
        fn refusing(id: &str) -> Fake {
            Fake { refused: Arc::new(HashSet::from([id.to_string()])), ..Fake::default() }
        }

        fn gate(&self, id: &str) -> oneshot::Sender<()> {
            let (open, gate) = oneshot::channel();
            self.gates.lock().unwrap().insert(id.to_string(), gate);
            open
        }

        fn log(&self) -> Vec<String> {
            self.log.lock().unwrap().clone()
        }
    }

    impl Starter for Fake {
        type Checked = bool;

        fn may_start(&self, _call: &Call) -> bool {
            true
        }

        fn check(&self, call: &Call) -> Boxed<bool> {
            let allowed = !self.refused.contains(&call.id);
            Box::pin(async move { allowed })
        }

        fn run(&self, call: &Call, checked: &bool) -> Option<Boxed<ToolOutput>> {
            if !*checked {
                return None;
            }
            self.log.lock().unwrap().push(format!("start {}", call.id));
            let gate = self.gates.lock().unwrap().remove(&call.id);
            let logged = Logged(self.log.clone(), call.id.clone());
            let id = call.id.clone();
            Some(Box::pin(async move {
                if let Some(gate) = gate {
                    let _ = gate.await;
                }
                logged.0.lock().unwrap().push(format!("end {id}"));
                drop(logged);
                ToolOutput::ok(id)
            }))
        }

        fn finished(&self, call: &Call, _checked: &bool, _output: &ToolOutput) -> Option<bool> {
            self.log.lock().unwrap().push(format!("shown {}", call.id));
            Some(true)
        }
    }

    fn call(id: &str, safe: bool) -> Call {
        Call { id: id.into(), name: "Bash".into(), input: Value::Null, safe, early: true }
    }

    async fn streaming() {
        tokio::task::yield_now().await;
    }

    #[tokio::test]
    async fn a_closed_call_starts_before_its_answer_ends() {
        let (early, fake) = (Early::new(), Fake::default());
        let _held = fake.gate("a");
        early
            .drive(async {
                early.add(call("a", true), || fake.clone());
                streaming().await;
                assert_eq!(fake.log(), ["start a"], "the call starts as its block closes");
            })
            .await;
        early.close();
    }

    #[tokio::test]
    async fn a_call_that_is_not_safe_waits_for_the_one_running() {
        let (early, fake) = (Early::new(), Fake::default());
        let first = fake.gate("a");
        let _second = fake.gate("b");
        early
            .drive(async {
                early.add(call("a", false), || fake.clone());
                early.add(call("b", false), || fake.clone());
                streaming().await;
                assert_eq!(fake.log(), ["start a"]);
                early.add(call("c", true), || fake.clone());
                streaming().await;
                assert_eq!(fake.log(), ["start a"]);
                first.send(()).unwrap();
                streaming().await;
                assert_eq!(fake.log(), ["start a", "end a", "drop a", "shown a", "start b"]);
            })
            .await;
        early.close();
        assert!(early.claim("c").await.is_none(), "a call that never started is not taken over");
    }

    #[tokio::test]
    async fn a_call_that_may_not_start_early_holds_the_calls_behind_it() {
        let (early, fake) = (Early::new(), Fake::default());
        early
            .drive(async {
                early.add(Call { early: false, ..call("a", true) }, || fake.clone());
                early.add(call("b", true), || fake.clone());
                streaming().await;
            })
            .await;
        early.close();
        assert!(fake.log().is_empty());
        assert!(early.claim("a").await.is_none());
        assert!(early.claim("b").await.is_none());
    }

    #[tokio::test]
    async fn a_repeated_block_id_stops_the_answers_calls() {
        let (early, fake) = (Early::new(), Fake::default());
        let _held = fake.gate("a");
        early
            .drive(async {
                early.add(call("a", false), || fake.clone());
                streaming().await;
                early.add(call("a", false), || fake.clone());
                early.add(call("b", true), || fake.clone());
                streaming().await;
            })
            .await;
        assert_eq!(fake.log(), ["start a", "drop a"], "the run was stopped and nothing else started");
        assert!(early.claim("a").await.is_none());
        assert!(early.claim("b").await.is_none());
    }

    #[tokio::test]
    async fn a_failed_answer_stops_its_running_calls() {
        let (early, fake) = (Early::new(), Fake::default());
        let _held = fake.gate("b");
        early
            .drive(async {
                early.add(call("a", true), || fake.clone());
                early.add(call("b", true), || fake.clone());
                streaming().await;
            })
            .await;
        early.cancel();
        assert_eq!(fake.log(), ["start a", "start b", "end a", "drop a", "shown a", "drop b"]);
        assert!(early.claim("b").await.is_none(), "a stopped call is not taken over");
        let finished: Vec<_> = early.take_finished().into_iter().map(|(id, _, output)| (id, output.content)).collect();
        assert_eq!(finished, [("a".to_string(), "a".to_string())], "the call that ended keeps its output");
    }

    #[tokio::test]
    async fn calls_are_taken_over_in_declaration_order() {
        let (early, fake) = (Early::new(), Fake::default());
        let (mut slow, fast) = (Some(fake.gate("slow")), fake.gate("fast"));
        early
            .drive(async {
                early.add(call("slow", true), || fake.clone());
                early.add(call("fast", true), || fake.clone());
                streaming().await;
                fast.send(()).unwrap();
                streaming().await;
            })
            .await;
        early.close();
        assert_eq!(fake.log(), ["start slow", "start fast", "end fast", "drop fast", "shown fast"]);
        let mut outputs = Vec::new();
        for id in ["slow", "fast"] {
            let claim = early.claim(id).await.expect("started early");
            let (run, _) = claim.run.expect("allowed");
            if let Some(slow) = slow.take() {
                assert!(!claim.shown);
                slow.send(()).unwrap();
            }
            outputs.push(early.drive(run).await.content);
        }
        assert_eq!(outputs, ["slow", "fast"]);
    }

    #[tokio::test]
    async fn a_call_its_checks_refused_never_runs_and_frees_the_queue() {
        let (early, fake) = (Early::new(), Fake::refusing("a"));
        let _held = fake.gate("b");
        early
            .drive(async {
                early.add(call("a", false), || fake.clone());
                early.add(call("b", false), || fake.clone());
                streaming().await;
            })
            .await;
        early.close();
        assert_eq!(fake.log(), ["start b"]);
        let refused = early.claim("a").await.expect("checked early");
        assert!(!refused.checked && refused.run.is_none());
    }

    #[tokio::test]
    async fn a_second_unsafe_call_starts_at_once_when_the_first_already_finished_mid_stream() {
        let (early, fake) = (Early::new(), Fake::default());
        let first = fake.gate("a");
        let second = fake.gate("b");
        early
            .drive(async {
                early.add(call("a", false), || fake.clone());
                streaming().await;
                assert_eq!(fake.log(), ["start a"]);
                first.send(()).unwrap();
                streaming().await;
                assert_eq!(fake.log(), ["start a", "end a", "drop a", "shown a"]);
                early.add(call("b", false), || fake.clone());
                streaming().await;
                assert_eq!(fake.log(), ["start a", "end a", "drop a", "shown a", "start b"]);
                second.send(()).unwrap();
                streaming().await;
                assert_eq!(
                    fake.log(),
                    ["start a", "end a", "drop a", "shown a", "start b", "end b", "drop b", "shown b"]
                );
            })
            .await;
        early.close();
        for id in ["a", "b"] {
            let claim = early.claim(id).await.expect("finished mid-stream");
            assert!(claim.shown, "mid-stream finished call must be marked shown");
            let (run, _) = claim.run.expect("finished call keeps output");
            assert_eq!(run.await.content, id);
        }
    }
}
