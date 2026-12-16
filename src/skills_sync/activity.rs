use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard};

static LAST_API_COMPLETION_MS: AtomicI64 = AtomicI64::new(0);
#[derive(Default)]
struct State {
    refcount: usize,
    main_loop: usize,
    parked: usize,
    generation: u64,
    chains: HashMap<String, usize>,
    chain_parks: HashMap<String, u64>,
}

impl State {
    fn begin(&mut self, main_loop: bool) -> bool {
        self.refcount += 1;
        if main_loop {
            self.main_loop += 1;
        }
        self.refcount as i64 - self.parked as i64 == 1
    }

    fn end(&mut self, main_loop: bool) {
        self.refcount = self.refcount.saturating_sub(1);
        if main_loop {
            self.main_loop = self.main_loop.saturating_sub(1);
        }
        if self.refcount == 0 && self.parked > 0 {
            self.parked = 0;
            self.generation += 1;
        }
    }

    fn park(&mut self, disabled: bool) -> Option<u64> {
        if disabled || self.parked >= self.refcount {
            return None;
        }
        self.parked += 1;
        Some(self.generation)
    }

    fn unpark(&mut self, generation: u64) -> bool {
        if self.generation != generation || self.parked == 0 {
            return false;
        }
        self.parked -= 1;
        self.refcount as i64 - self.parked as i64 == 1
    }

    fn parked_on_user(&self, disabled: bool) -> bool {
        !disabled && self.parked > 0 && self.refcount <= self.parked
    }

    fn block_chain(&mut self, agent: &str, idle_disabled: bool) {
        let prompts = self.chains.entry(agent.to_string()).or_insert(0);
        *prompts += 1;
        if *prompts == 1 && self.chains.len() <= self.main_loop {
            if let Some(generation) = self.park(idle_disabled) {
                self.chain_parks.insert(agent.to_string(), generation);
            }
        }
    }

    fn unblock_chain(&mut self, agent: &str) -> bool {
        match self.chains.get_mut(agent) {
            Some(prompts) if *prompts > 1 => {
                *prompts -= 1;
                false
            }
            Some(_) => {
                self.chains.remove(agent);
                self.chain_parks.remove(agent).is_some_and(|generation| self.unpark(generation))
            }
            None => false,
        }
    }
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Mutex::default);

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|error| error.into_inner())
}

fn idle_disabled() -> bool {
    crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_AWAITING_USER_IDLE")
}

fn note_work_started(started: bool) {
    if started {
        WORK_STARTS.fetch_add(1, Ordering::SeqCst);
    }
}

static WORK_STARTS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn api_completed() {
    LAST_API_COMPLETION_MS.store(super::store::now_ms(), Ordering::SeqCst);
}

pub(crate) fn last_api_completion_ms() -> Option<i64> {
    Some(LAST_API_COMPLETION_MS.load(Ordering::SeqCst)).filter(|at| *at > 0)
}

#[must_use]
pub(crate) struct Activity {
    main_loop: bool,
}

fn begin(main_loop: bool) -> Activity {
    note_work_started(state().begin(main_loop));
    Activity { main_loop }
}

pub(crate) fn api_call(main_loop: bool) -> Activity {
    begin(main_loop)
}

pub(crate) fn tool_exec(main_loop: bool) -> Activity {
    begin(main_loop)
}

impl Drop for Activity {
    fn drop(&mut self) {
        state().end(self.main_loop);
    }
}

#[must_use]
pub(crate) struct Park(Option<u64>);

pub(crate) fn park() -> Park {
    Park(state().park(idle_disabled()))
}

impl Drop for Park {
    fn drop(&mut self) {
        if let Some(generation) = self.0 {
            note_work_started(state().unpark(generation));
        }
    }
}

pub(crate) fn parked_on_user() -> bool {
    state().parked_on_user(idle_disabled())
}

#[cfg(test)]
pub(crate) fn parked_count() -> usize {
    state().parked
}

#[must_use]
pub(crate) struct ChainPrompt(Option<String>);

pub(crate) fn chain_prompt(agent: &str) -> ChainPrompt {
    if crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_NESTED_CHAIN_IDLE") {
        return ChainPrompt(None);
    }
    state().block_chain(agent, idle_disabled());
    ChainPrompt(Some(agent.to_string()))
}

impl Drop for ChainPrompt {
    fn drop(&mut self) {
        if let Some(agent) = &self.0 {
            note_work_started(state().unblock_chain(agent));
        }
    }
}

pub(crate) fn background_work() -> bool {
    let state = state();
    state.refcount > 0 && !state.parked_on_user(idle_disabled())
}

pub(crate) fn work_starts() -> u64 {
    WORK_STARTS.load(Ordering::SeqCst)
}

pub(crate) fn idle_for(ms: i64, turn_running: bool, since_interaction_ms: i64, last_api_ms: Option<i64>, now_ms: i64) -> bool {
    let since_api = last_api_ms.map_or(i64::MAX, |at| now_ms - at);
    !turn_running && since_interaction_ms.min(since_api) > ms
}

#[cfg(test)]
mod tests {
    use super::State;

    #[test]
    fn a_session_whose_work_all_waits_on_a_person_is_parked() {
        let mut state = State::default();
        assert!(state.park(false).is_none(), "nothing in flight to park");
        assert!(state.begin(true));
        let parked = state.park(false).expect("one activity to park");
        assert!(state.parked_on_user(false));
        assert!(!state.parked_on_user(true), "CLAUDE_CODE_DISABLE_AWAITING_USER_IDLE");
        assert!(state.park(false).is_none(), "parks never outnumber activities");
        assert!(state.begin(true));
        assert!(!state.parked_on_user(false));
        state.end(true);
        assert!(state.unpark(parked));
        assert!(!state.parked_on_user(false));
    }

    #[test]
    fn a_drain_drops_the_parks_and_an_old_park_releases_nothing() {
        let mut state = State::default();
        state.begin(false);
        let parked = state.park(false).unwrap();
        state.end(false);
        assert_eq!(state.parked, 0);
        assert!(state.begin(false));
        let fresh = state.park(false).unwrap();
        assert!(!state.unpark(parked), "a park from before the drain");
        assert!(state.parked_on_user(false));
        assert!(state.unpark(fresh));
    }

    #[test]
    fn a_foreground_chain_prompt_parks_while_no_more_chains_wait_than_the_main_loop_runs() {
        let mut state = State::default();
        state.begin(false);
        state.block_chain("a1", false);
        assert!(!state.parked_on_user(false));
        assert!(!state.unblock_chain("a1"));
        state.end(false);
        state.begin(true);
        state.block_chain("a1", false);
        state.block_chain("a1", false);
        assert!(state.parked_on_user(false));
        state.block_chain("a2", false);
        assert_eq!(state.parked, 1);
        assert!(!state.unblock_chain("a1"), "a1 still has a prompt up");
        assert!(state.parked_on_user(false));
        assert!(state.unblock_chain("a1"));
        assert!(!state.parked_on_user(false));
        assert!(!state.unblock_chain("a2"));
    }
}
