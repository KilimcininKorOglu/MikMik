use std::time::Duration;

use tokio::time::Instant;

const VARIABLE: &str = "CLAUDE_CODE_EXIT_AFTER_STOP_DELAY";

#[derive(Debug, Default)]
pub struct IdleExit {
    delay: Option<Duration>,
    idle_since: Option<Instant>,
    next_check: Option<Instant>,
}

impl IdleExit {
    pub fn from_env() -> Self {
        Self::with_delay_ms(crate::env_registry::env_int(VARIABLE))
    }

    fn with_delay_ms(ms: Option<i64>) -> Self {
        let delay = ms.filter(|ms| *ms > 0).map(|ms| Duration::from_millis(ms as u64));
        Self { delay, idle_since: None, next_check: None }
    }

    pub fn start(&mut self, idle_now: bool) {
        let Some(delay) = self.delay else { return };
        let now = Instant::now();
        self.idle_since = idle_now.then_some(now);
        self.next_check = Some(now + delay);
    }

    pub fn stop(&mut self) {
        self.next_check = None;
        self.idle_since = None;
    }

    pub async fn expired(&mut self, is_idle: impl Fn() -> bool) {
        let Some(delay) = self.delay else { return std::future::pending().await };
        loop {
            let Some(at) = self.next_check else { return std::future::pending().await };
            tokio::time::sleep_until(at).await;
            let now = Instant::now();
            if !is_idle() {
                self.idle_since = None;
                self.next_check = Some(now + delay);
                continue;
            }
            match self.idle_since {
                Some(since) if now.duration_since(since) >= delay => {
                    self.next_check = None;
                    crate::skills::debug_log_line(&format!("Exiting after {}ms of idle time", delay.as_millis()));
                    return;
                }
                Some(since) => {
                    self.next_check = Some(now + delay.saturating_sub(now.duration_since(since)).max(Duration::from_millis(1)));
                }
                None => {
                    self.idle_since = Some(now);
                    self.next_check = Some(now + delay);
                }
            }
        }
    }
}

pub fn session_idle(rt: &crate::tools::Runtime) -> bool {
    rt.inbound.lock().map_or(false, |queue| queue.is_empty())
        && rt.tasks.lock().map_or(false, |tasks| tasks.running.is_empty())
        && !rt.has_pending_notification()
        && !rt.observers.busy()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nonpositive_or_missing_delay_leaves_the_timer_off() {
        for ms in [None, Some(0), Some(-5)] {
            let mut timer = IdleExit::with_delay_ms(ms);
            timer.start(true);
            assert!(timer.next_check.is_none(), "{ms:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn exits_after_one_idle_delay_and_restarts_after_a_busy_check() {
        let busy = std::cell::Cell::new(true);
        let mut timer = IdleExit::with_delay_ms(Some(1000));
        timer.start(false);
        let began = tokio::time::Instant::now();
        let check = || {
            let idle = !busy.get();
            busy.set(false);
            idle
        };
        timer.expired(check).await;
        assert_eq!(began.elapsed(), Duration::from_millis(3000));
    }

    #[tokio::test(start_paused = true)]
    async fn idle_at_the_turn_end_exits_at_the_first_check_and_stop_disarms() {
        let mut timer = IdleExit::with_delay_ms(Some(500));
        timer.start(true);
        let began = tokio::time::Instant::now();
        timer.expired(|| true).await;
        assert_eq!(began.elapsed(), Duration::from_millis(500));
        timer.start(true);
        timer.stop();
        let waited = tokio::time::timeout(Duration::from_secs(60), timer.expired(|| true)).await;
        assert!(waited.is_err());
    }
}
