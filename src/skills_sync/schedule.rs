use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::{Engine, Trigger};

const INTERVAL_MINUTES: f64 = 10.0;
const DEFAULT_INTERVAL_MS: i64 = 600_000;
const BACKOFF_INTERVALS: i64 = 4;
const INTERVAL_FLAG: &str = "tengu_claudeai_skills_sync_interval_minutes";
const MIN_MINUTES: f64 = 5.0;
const MAX_MINUTES: f64 = 1440.0;
const IDLE_FLAG: &str = "tengu_claudeai_skills_sync_idle_intervals";
const IDLE_INTERVALS: f64 = 4.0;
const MAX_IDLE_INTERVALS: f64 = 4.0;
const MAX_IDLE_MS: i64 = 3_600_000;
const JITTER_BASE_MS: i64 = 30_000;
const JITTER_SPREAD_MS: i64 = 60_000;
pub(super) const WAKE_SETTLE_MS: i64 = 180_000;
pub(super) const LATE_MS: i64 = 45_000;
const ACTIVITY_POLL: Duration = Duration::from_millis(1000);

pub(super) fn interval_ms(flag: Option<&Value>) -> i64 {
    let minutes = match flag {
        None => INTERVAL_MINUTES,
        Some(value) => match value.as_f64() {
            Some(minutes) if minutes > 0.0 => minutes,
            _ => return DEFAULT_INTERVAL_MS,
        },
    };
    (minutes.clamp(MIN_MINUTES, MAX_MINUTES) * 60_000.0) as i64
}

pub(super) fn idle_interval_ms(interval: i64, flag: Option<&Value>) -> i64 {
    let count = match flag {
        None => IDLE_INTERVALS,
        Some(value) => value.as_f64().map_or(IDLE_INTERVALS, |count| count.clamp(1.0, MAX_IDLE_INTERVALS)),
    };
    interval.max(((interval as f64 * count) as i64).min(MAX_IDLE_MS))
}

pub(super) fn jitter_ms() -> i64 {
    JITTER_BASE_MS + (rand_unit() * JITTER_SPREAD_MS as f64).floor() as i64
}

pub(super) fn rand_unit() -> f64 {
    (uuid::Uuid::new_v4().as_u128() % 1_000_000) as f64 / 1_000_000.0
}

pub(super) fn backoff_ms(interval: i64, failures: u32) -> i64 {
    let doubled = interval.saturating_mul(1i64 << failures.saturating_sub(1).min(40));
    doubled.min(interval * BACKOFF_INTERVALS)
}

#[derive(Debug, Clone)]
pub(crate) struct Armed {
    pub trigger: Trigger,
    pub delay_ms: i64,
    pub wall_ms: i64,
    pub mono: Instant,
    pub woken: bool,
    pub id: u64,
}

impl Engine {
    pub(super) fn interval(&self) -> i64 {
        interval_ms(self.ctx.probe.flag(INTERVAL_FLAG).as_ref())
    }

    pub(super) fn idle_interval(&self) -> i64 {
        idle_interval_ms(self.interval(), self.ctx.probe.flag(IDLE_FLAG).as_ref())
    }

    pub(super) fn idle_now(&self) -> bool {
        let interval = self.interval();
        self.idle_interval() > interval && self.ctx.probe.idle_for(interval) && !self.ctx.probe.background_work()
    }

    pub(super) fn arm(self: &Arc<Self>, state: &mut super::State, delay_ms: i64, trigger: Trigger, woken: bool) {
        state.timer_ids += 1;
        state.resync = Some(Armed { trigger, delay_ms, wall_ms: super::store::now_ms(), mono: Instant::now(), woken, id: state.timer_ids });
        self.ensure_timer_thread(state);
        self.changed.notify_all();
    }

    pub(super) fn arm_first(self: &Arc<Self>) {
        let mut state = self.lock();
        if state.resync.is_some() {
            return;
        }
        let delay = backoff_ms(self.interval(), state.consecutive_failed_rounds);
        self.arm(&mut state, delay, Trigger::Resync, false);
    }

    pub(super) fn rearm(self: &Arc<Self>, state: &mut super::State, delay_ms: i64) {
        if state.resync.is_none() {
            return;
        }
        self.arm(state, delay_ms, Trigger::Resync, false);
    }

    pub(super) fn rearm_after_round(self: &Arc<Self>) {
        let mut state = self.lock();
        let delay = backoff_ms(self.interval(), state.consecutive_failed_rounds);
        self.rearm(&mut state, delay);
    }

    fn skip_after_sleep(self: &Arc<Self>, state: &mut super::State, late_ms: i64, woken: bool) {
        crate::skills::debug_log_line(&format!("skills sync: resync skipped after sleep (late {late_ms}ms)"));
        self.arm(state, WAKE_SETTLE_MS, Trigger::WakeSettle, woken);
    }

    pub(super) fn await_activity(self: &Arc<Self>, state: &mut super::State) {
        if state.awaiting_activity.is_none() {
            state.awaiting_activity = Some(self.ctx.probe.activity());
            self.ensure_timer_thread(state);
            self.changed.notify_all();
        }
    }

    pub(super) fn on_activity(self: &Arc<Self>, state: &mut super::State) {
        let Some(armed) = state.resync.clone() else { return };
        if armed.trigger == Trigger::WakeSettle {
            return;
        }
        let now = super::store::now_ms();
        let suspended = now - armed.wall_ms - armed.mono.elapsed().as_millis() as i64;
        if suspended > LATE_MS && state.consecutive_failed_rounds == 0 {
            self.skip_after_sleep(state, suspended, true);
            return;
        }
        let floor = if state.consecutive_failed_rounds > 0 { backoff_ms(self.interval(), state.consecutive_failed_rounds) } else { 0 };
        if armed.wall_ms.saturating_add(armed.delay_ms) - now > floor {
            self.arm(state, floor, Trigger::Resync, true);
        }
    }

    fn ensure_timer_thread(self: &Arc<Self>, state: &mut super::State) {
        if state.timer_thread {
            return;
        }
        state.timer_thread = true;
        let engine = Arc::clone(self);
        std::thread::Builder::new().name("skills-sync-resync".into()).spawn(move || engine.timer_loop()).ok();
    }

    fn timer_loop(self: Arc<Self>) {
        let mut state = self.lock();
        loop {
            if state.stopped {
                return;
            }
            if let Some((typed, starts)) = state.awaiting_activity {
                let (now_typed, now_starts) = self.ctx.probe.activity();
                if now_typed > typed || now_starts != starts {
                    state.awaiting_activity = None;
                    if state.syncing {
                        state.activity_after_round = true;
                    } else {
                        self.on_activity(&mut state);
                    }
                    continue;
                }
            }
            let Some(armed) = state.resync.clone() else {
                let poll = state_poll(&state);
                state = self.wait(state, poll);
                continue;
            };
            let elapsed = armed.mono.elapsed().as_millis() as i64;
            if elapsed < armed.delay_ms {
                let remaining = Duration::from_millis((armed.delay_ms - elapsed).min(i64::from(u32::MAX)) as u64);
                let poll = state_poll(&state).map_or(remaining, |poll| poll.min(remaining));
                state = self.wait(state, Some(poll));
                continue;
            }
            let due = armed.wall_ms + armed.delay_ms;
            let late = (super::store::now_ms() - due).max(0);
            if late > LATE_MS {
                self.skip_after_sleep(&mut state, late, false);
                continue;
            }
            state.resync = Some(Armed { delay_ms: i64::MAX, ..armed.clone() });
            drop(state);
            let round = super::RoundRequest { trigger: armed.trigger, tick_late_ms: Some(late), woken: armed.woken };
            self.run(round);
            state = self.lock();
            // Re-arm unless the round (or a reload) armed another timer.
            if state.timer_ids == armed.id {
                let delay = backoff_ms(self.interval(), state.consecutive_failed_rounds);
                self.arm(&mut state, delay, Trigger::Resync, false);
            }
        }
    }
}

fn state_poll(state: &super::State) -> Option<Duration> {
    state.awaiting_activity.map(|_| ACTIVITY_POLL)
}
