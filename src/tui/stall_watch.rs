use std::time::{Duration, Instant, SystemTime};

const SLEEP_DRIFT_MS: f64 = 5000.0;

pub(super) struct StallWatch {
    interval: Duration,
    last_wall: SystemTime,
    last_monotonic: Instant,
}

impl StallWatch {
    pub(super) fn new() -> StallWatch {
        let remote = crate::env_registry::env_bool("CLAUDE_CODE_REMOTE");
        let interval = Duration::from_millis(if remote { 1000 } else { 200 });
        StallWatch { interval, last_wall: SystemTime::now(), last_monotonic: Instant::now() }
    }

    pub(super) fn likely_slept(&mut self) -> bool {
        let monotonic = Instant::now();
        let since = monotonic.duration_since(self.last_monotonic);
        if since < self.interval {
            return false;
        }
        let wall = SystemTime::now();
        let wall_elapsed = match wall.duration_since(self.last_wall) {
            Ok(elapsed) => elapsed.as_secs_f64() * 1000.0,
            Err(behind) => -behind.duration().as_secs_f64() * 1000.0,
        };
        let interval = (since.as_secs_f64() * 1000.0).round().min(self.interval.as_secs_f64() * 1000.0);
        self.last_wall = wall;
        self.last_monotonic = monotonic;
        wall_elapsed - interval > SLEEP_DRIFT_MS
    }

    pub(super) fn rested(&mut self) -> bool {
        let monotonic = Instant::now();
        let wall = SystemTime::now();
        let since = monotonic.duration_since(self.last_monotonic).as_secs_f64() * 1000.0;
        let wall_elapsed = match wall.duration_since(self.last_wall) {
            Ok(elapsed) => elapsed.as_secs_f64() * 1000.0,
            Err(behind) => -behind.duration().as_secs_f64() * 1000.0,
        };
        self.last_wall = wall;
        self.last_monotonic = monotonic;
        wall_elapsed - since > SLEEP_DRIFT_MS
    }
}
