use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use crate::oauth::LoginSince;
use crate::quota_state::Limits;

const FUTURE_RESETS: u32 = 2;
const PAST_RESETS: u32 = 2;
pub(crate) const POLL_MS: f64 = 30_000.0;
pub(crate) const JITTER_FLOOR_MS: f64 = 30_000.0;
pub(crate) const JITTER_MS: f64 = 90_000.0;
const HORIZON_MS: f64 = 86_400_000.0;
pub(crate) const RERUN_SUFFIX: &str = " (after usage limit)";
pub(crate) const WAIT_TURNED_OFF: &str = "usage-limit wait turned off";

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Status {
    pub resets_at: f64,
    pub resume_at_ms: f64,
    pub waiting_agents: usize,
    pub held_for_login: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ended {
    Resumed,
    Aborted,
    Revoked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Off {
    Killswitch,
    SettingOff,
}

pub(crate) enum Join {
    Declined(Option<String>),
    Aborted,
    Waiting(tokio::sync::watch::Receiver<Option<Ended>>),
}

pub(crate) trait Host: Send + Sync + 'static {
    fn now_ms(&self) -> f64;
    fn aborted(&self) -> bool;
    fn log(&self, line: &str);
    fn changed(&self, status: Option<Status>);
    fn may_wait(&self) -> bool;
    fn switched_off(&self) -> Option<Off>;
    fn attended(&self) -> bool;
    fn account(&self) -> Option<String>;
    fn login_since(&self, armed_for: Option<&str>) -> LoginSince;
    fn reload_credentials(&self);
    fn human_prompts(&self) -> u64;
    fn announce_held(&self);
    fn jitter_ms(&self) -> f64;
    fn sleep(&self, ms: f64) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

struct Pause {
    status: Status,
    ended: tokio::sync::watch::Receiver<Option<Ended>>,
}

#[derive(Default)]
struct State {
    future_waits: u32,
    past_waits: u32,
    pause: Option<Pause>,
}

pub(crate) struct LimitWait<H: Host> {
    host: Arc<H>,
    state: Arc<Mutex<State>>,
}

impl<H: Host> LimitWait<H> {
    pub(crate) fn new(host: Arc<H>) -> Self {
        Self { host, state: Arc::default() }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub(crate) fn status(&self) -> Option<Status> {
        self.lock().pause.as_ref().map(|pause| pause.status)
    }

    pub(crate) async fn when_clear(&self) {
        loop {
            let ended = match &self.lock().pause {
                Some(pause) => pause.ended.clone(),
                None => return,
            };
            wait_ended(ended).await;
        }
    }

    pub(crate) fn join(&self, limits: &Limits, daily_cap_paused: bool) -> Join {
        if self.host.aborted() {
            return Join::Aborted;
        }
        if !limits.blocks_until_reset()
            || daily_cap_paused
            || limits.rate_limit_type.as_deref() == Some("seven_day_overage_included")
            || !self.host.may_wait()
        {
            return Join::Declined(None);
        }
        let resets_at = limits.resets_at.unwrap_or(0.0);
        let now = self.host.now_ms();
        let reset_ms = resets_at * 1000.0;
        if reset_ms - now > HORIZON_MS {
            return Join::Declined(Some(format!("usage limit; resets {}, too far out to wait for", reset_words(resets_at))));
        }
        let resume_at_ms = (reset_ms.max(now) + self.host.jitter_ms()).floor();
        let mut state = self.lock();
        if let Some(pause) = state.pause.as_mut() {
            pause.status.resets_at = pause.status.resets_at.max(resets_at);
            pause.status.resume_at_ms = pause.status.resume_at_ms.max(resume_at_ms);
            pause.status.waiting_agents += 1;
            let (status, ended) = (pause.status, pause.ended.clone());
            drop(state);
            self.host.changed(Some(status));
            return Join::Waiting(ended);
        }
        let past = reset_ms <= now;
        if if past { state.past_waits >= PAST_RESETS } else { state.future_waits >= FUTURE_RESETS } {
            let waited = if past { PAST_RESETS } else { FUTURE_RESETS };
            return Join::Declined(Some(format!("usage limit; resets {}, and this run already waited for {waited} resets", reset_words(resets_at))));
        }
        if past {
            state.past_waits += 1;
        } else {
            state.future_waits += 1;
        }
        let status = Status { resets_at, resume_at_ms, waiting_agents: 1, held_for_login: false };
        let (sender, ended) = tokio::sync::watch::channel(None);
        state.pause = Some(Pause { status, ended: ended.clone() });
        drop(state);
        let phrase = resets_phrase(resets_at).map(|phrase| format!(" \u{b7} {phrase}")).unwrap_or_default();
        self.host.log(&format!("Usage limit reached{phrase}. Workflow paused; waiting agents re-run shortly after the reset."));
        self.host.changed(Some(status));
        let (host, shared) = (self.host.clone(), self.state.clone());
        let armed_for = host.account();
        tokio::spawn(async move {
            let outcome = run_pause(&*host, &shared, armed_for.as_deref()).await;
            let status = shared.lock().unwrap_or_else(|error| error.into_inner()).pause.take().map(|pause| pause.status);
            host.changed(None);
            if let Some(status) = status {
                let agents = format!("{} waiting {}", status.waiting_agents, if status.waiting_agents == 1 { "agent" } else { "agents" });
                match outcome {
                    Ended::Resumed => host.log(&format!(
                        "{}. Re-running {agents}.",
                        if status.held_for_login { "Continuing on this login" } else { "Usage limit reset" }
                    )),
                    Ended::Revoked => host.log(&format!("Waiting for usage limits to reset was turned off. {agents} will not run again.")),
                    Ended::Aborted => {}
                }
            }
            let _ = sender.send(Some(outcome));
        });
        Join::Waiting(ended)
    }
}

pub(crate) async fn wait_ended(mut ended: tokio::sync::watch::Receiver<Option<Ended>>) -> Ended {
    loop {
        if let Some(outcome) = *ended.borrow_and_update() {
            return outcome;
        }
        if ended.changed().await.is_err() {
            return ended.borrow().unwrap_or(Ended::Aborted);
        }
    }
}

async fn run_pause<H: Host>(host: &H, shared: &Mutex<State>, armed_for: Option<&str>) -> Ended {
    let status = || shared.lock().unwrap_or_else(|error| error.into_inner()).pause.as_ref().map(|pause| pause.status);
    let Some(first) = status() else { return Ended::Aborted };
    let mut left = first.resume_at_ms - host.now_ms();
    let mut held = first.held_for_login;
    let mut prompts_at_hold = 0;
    let off = loop {
        host.sleep(if held { POLL_MS } else { left.clamp(0.0, POLL_MS) }).await;
        let resume_at = status().map_or(first.resume_at_ms, |status| status.resume_at_ms);
        left = resume_at - host.now_ms();
        if host.attended() && !host.aborted() {
            if left <= 0.0 && !held {
                host.reload_credentials();
                left = resume_at - host.now_ms();
            }
            let was = held;
            held = match host.login_since(armed_for) {
                LoginSince::Other => true,
                LoginSince::Missing => was || left <= 0.0,
                LoginSince::Same => false,
            };
            if held != was {
                prompts_at_hold = host.human_prompts();
                let mut state = shared.lock().unwrap_or_else(|error| error.into_inner());
                let changed = state.pause.as_mut().map(|pause| {
                    pause.status.held_for_login = held;
                    pause.status
                });
                drop(state);
                host.changed(changed);
                if held {
                    host.announce_held();
                }
            }
        }
        let off = if held { None } else { host.switched_off() };
        let keep = if held { prompts_at_hold == host.human_prompts() } else { left > 0.0 };
        if host.aborted() || off.is_some() || !keep {
            break off;
        }
    };
    if host.aborted() {
        Ended::Aborted
    } else if off.is_some() {
        Ended::Revoked
    } else {
        Ended::Resumed
    }
}

fn reset_words(resets_at: f64) -> String {
    crate::usage_limits::when(resets_at, true, true, false).unwrap_or_else(|| "at an unknown time".into())
}

fn resets_phrase(resets_at: f64) -> Option<String> {
    let when = crate::usage_limits::when(resets_at, true, true, false)?;
    Some(if when.starts_with(|c: char| c.is_ascii_digit()) { format!("resets at {when}") } else { format!("resets {when}") })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    #[derive(Default)]
    struct Fake {
        aborted: AtomicBool,
        logs: Mutex<Vec<String>>,
        login: Mutex<Option<String>>,
        prompts: AtomicU64,
        held_announced: AtomicU64,
        off: Mutex<Option<Off>>,
        start: Mutex<Option<tokio::time::Instant>>,
    }

    impl Host for Fake {
        fn now_ms(&self) -> f64 {
            let start = *self.start.lock().unwrap().get_or_insert_with(tokio::time::Instant::now);
            1_000_000_000.0 + start.elapsed().as_millis() as f64
        }
        fn aborted(&self) -> bool {
            self.aborted.load(Ordering::SeqCst)
        }
        fn log(&self, line: &str) {
            self.logs.lock().unwrap().push(line.to_string());
        }
        fn changed(&self, _status: Option<Status>) {}
        fn may_wait(&self) -> bool {
            true
        }
        fn switched_off(&self) -> Option<Off> {
            *self.off.lock().unwrap()
        }
        fn attended(&self) -> bool {
            true
        }
        fn account(&self) -> Option<String> {
            self.login.lock().unwrap().clone()
        }
        fn login_since(&self, armed_for: Option<&str>) -> LoginSince {
            match (self.login.lock().unwrap().as_deref(), armed_for) {
                (None, Some(_)) => LoginSince::Missing,
                (Some(now), Some(armed)) if now != armed => LoginSince::Other,
                _ => LoginSince::Same,
            }
        }
        fn reload_credentials(&self) {}
        fn human_prompts(&self) -> u64 {
            self.prompts.load(Ordering::SeqCst)
        }
        fn announce_held(&self) {
            self.held_announced.fetch_add(1, Ordering::SeqCst);
        }
        fn jitter_ms(&self) -> f64 {
            JITTER_FLOOR_MS
        }
        fn sleep(&self, ms: f64) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            Box::pin(tokio::time::sleep(std::time::Duration::from_millis(ms.max(0.0) as u64)))
        }
    }

    fn refusal(host: &Fake, in_ms: f64) -> Limits {
        Limits { status: "rejected".into(), resets_at: Some((host.now_ms() + in_ms) / 1000.0), ..Default::default() }
    }

    fn waiting(join: Join) -> tokio::sync::watch::Receiver<Option<Ended>> {
        match join {
            Join::Waiting(ended) => ended,
            Join::Declined(note) => panic!("declined: {note:?}"),
            Join::Aborted => panic!("aborted"),
        }
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn refused_agents_share_one_pause_until_the_reset() {
        let host = Arc::new(Fake { login: Mutex::new(Some("acct/org".into())), ..Default::default() });
        let wait = LimitWait::new(host.clone());
        let first = waiting(wait.join(&refusal(&host, 60_000.0), false));
        let second = waiting(wait.join(&refusal(&host, 60_000.0), false));
        assert_eq!(wait.status().unwrap().waiting_agents, 2);
        assert_eq!(wait_ended(first).await, Ended::Resumed);
        assert_eq!(wait_ended(second).await, Ended::Resumed);
        assert!(wait.status().is_none());
        let logs = host.logs.lock().unwrap().clone();
        assert!(logs[0].starts_with("Usage limit reached") && logs[0].ends_with(". Workflow paused; waiting agents re-run shortly after the reset."));
        assert_eq!(logs[1], "Usage limit reset. Re-running 2 waiting agents.");
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_login_change_holds_the_pause_until_a_prompt() {
        let host = Arc::new(Fake { login: Mutex::new(Some("acct/org".into())), ..Default::default() });
        let wait = LimitWait::new(host.clone());
        let mut ended = waiting(wait.join(&refusal(&host, 10_000.0), false));
        *host.login.lock().unwrap() = Some("other/org".into());
        tokio::time::sleep(std::time::Duration::from_millis(600_000)).await;
        assert!(ended.borrow_and_update().is_none(), "held past the reset");
        assert!(wait.status().unwrap().held_for_login);
        assert_eq!(host.held_announced.load(Ordering::SeqCst), 1);
        host.prompts.fetch_add(1, Ordering::SeqCst);
        assert_eq!(wait_ended(ended).await, Ended::Resumed);
        assert_eq!(host.logs.lock().unwrap().last().unwrap(), "Continuing on this login. Re-running 1 waiting agent.");
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn the_earlier_login_returning_releases_the_hold() {
        let host = Arc::new(Fake { login: Mutex::new(Some("acct/org".into())), ..Default::default() });
        let wait = LimitWait::new(host.clone());
        let ended = waiting(wait.join(&refusal(&host, 10_000.0), false));
        *host.login.lock().unwrap() = Some("other/org".into());
        tokio::time::sleep(std::time::Duration::from_millis(120_000)).await;
        assert!(wait.status().unwrap().held_for_login);
        *host.login.lock().unwrap() = Some("acct/org".into());
        assert_eq!(wait_ended(ended).await, Ended::Resumed);
        assert_eq!(host.logs.lock().unwrap().last().unwrap(), "Usage limit reset. Re-running 1 waiting agent.");
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_run_waits_for_two_resets_then_declines() {
        let host = Arc::new(Fake::default());
        let wait = LimitWait::new(host.clone());
        for _ in 0..2 {
            let ended = waiting(wait.join(&refusal(&host, 1_000.0), false));
            assert_eq!(wait_ended(ended).await, Ended::Resumed);
        }
        let Join::Declined(Some(note)) = wait.join(&refusal(&host, 1_000.0), false) else { panic!("a third reset is waited for") };
        assert!(note.starts_with("usage limit; resets ") && note.ends_with(", and this run already waited for 2 resets"), "{note}");
        let Join::Declined(Some(note)) = wait.join(&refusal(&host, 2.0 * HORIZON_MS), false) else { panic!("waited past a day") };
        assert!(note.ends_with(", too far out to wait for"), "{note}");
        assert!(matches!(wait.join(&refusal(&host, 1_000.0), true), Join::Declined(None)));
        let overage = Limits { is_using_overage: true, ..refusal(&host, 1_000.0) };
        assert!(matches!(wait.join(&overage, false), Join::Declined(None)));
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_wait_turned_off_does_not_run_the_agents_again() {
        let host = Arc::new(Fake::default());
        let wait = LimitWait::new(host.clone());
        let ended = waiting(wait.join(&refusal(&host, 3_600_000.0), false));
        *host.off.lock().unwrap() = Some(Off::SettingOff);
        assert_eq!(wait_ended(ended).await, Ended::Revoked);
        assert_eq!(host.logs.lock().unwrap().last().unwrap(), "Waiting for usage limits to reset was turned off. 1 waiting agent will not run again.");
    }
}
