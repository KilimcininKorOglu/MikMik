use std::time::{Duration, Instant, SystemTime};

const THRESHOLD_MS: i64 = 500;
const SLEEP_DRIFT_MS: i64 = 5000;
const MAX_SLACK_MS: f64 = 10_000.0;
const LOCAL_INTERVAL_MS: u64 = 200;
const REMOTE_INTERVAL_MS: u64 = 1000;
const REST_INTERVAL_MS: u64 = 1000;
const REST_AFTER_QUIET_MS: u64 = 30_000;
const REMOTE_REST_INTERVAL_MS: u64 = 10_000;
const REMOTE_REST_AFTER_QUIET_MS: u64 = 30_000;
const REST_GATE: &str = "tengu_rusty_orchard";
const START_GATE: &str = "tengu_drift_lantern";

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Classified {
    pub wall_elapsed_ms: i64,
    pub wall_drift_ms: i64,
    pub monotonic_stall_ms: i64,
    pub clock_jump_ms: i64,
    pub timer_slack_ms: Option<f64>,
    pub is_stall: bool,
    pub is_late_within_timer_slack: bool,
    pub is_monotonic_stall: bool,
    pub likely_sleep: bool,
}

pub fn classify(wall_elapsed_ms: i64, monotonic_elapsed_ms: f64, interval_ms: i64, timer_slack_ms: Option<f64>, cpu_ms: f64) -> Classified {
    let wall_drift_ms = wall_elapsed_ms - interval_ms;
    let monotonic_stall_ms = (monotonic_elapsed_ms - interval_ms as f64).round() as i64;
    let clock_jump_ms = wall_drift_ms - monotonic_stall_ms;
    let allowance = timer_slack_ms.unwrap_or(0.0).min(MAX_SLACK_MS).min(((monotonic_stall_ms as f64) - cpu_ms).max(0.0));
    let is_monotonic_stall = monotonic_stall_ms as f64 - allowance > THRESHOLD_MS as f64;
    let is_stall = wall_drift_ms as f64 - allowance > THRESHOLD_MS as f64 || is_monotonic_stall;
    Classified {
        wall_elapsed_ms,
        wall_drift_ms,
        monotonic_stall_ms,
        clock_jump_ms,
        timer_slack_ms,
        is_stall,
        is_late_within_timer_slack: !is_stall && (wall_drift_ms > THRESHOLD_MS || monotonic_stall_ms > THRESHOLD_MS),
        is_monotonic_stall,
        likely_sleep: wall_drift_ms > SLEEP_DRIFT_MS,
    }
}

#[derive(Clone, Copy, Debug)]
pub struct WriteSpan {
    pub started: Instant,
    pub ended: Instant,
    pub bytes: usize,
}

fn blocked_write(write: Option<WriteSpan>, monotonic_stall: bool, previous: Instant, now: Instant, interval_ms: i64) -> (bool, Option<(i64, usize)>) {
    let Some(write) = write.filter(|write| monotonic_stall && write.ended >= previous) else { return (false, None) };
    let due = previous + Duration::from_millis(interval_ms.max(0) as u64);
    let slack = Duration::from_millis(50);
    let blocked = write.started <= due + slack && write.ended + slack >= now;
    (blocked, Some((write.ended.duration_since(write.started).as_millis() as i64, write.bytes)))
}

#[cfg(unix)]
fn resources() -> Option<(f64, i64)> {
    // SAFETY: `getrusage` fills the zeroed struct it is handed.
    let usage = unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        if libc::getrusage(libc::RUSAGE_SELF, &mut usage) != 0 {
            return None;
        }
        usage
    };
    let ms = |time: libc::timeval| time.tv_sec as f64 * 1000.0 + time.tv_usec as f64 / 1000.0;
    Some((ms(usage.ru_utime) + ms(usage.ru_stime), usage.ru_majflt as i64))
}

#[cfg(not(unix))]
fn resources() -> Option<(f64, i64)> {
    None
}

fn timer_slack_ms() -> Option<f64> {
    let text = std::fs::read_to_string("/proc/self/timerslack_ns").ok()?;
    let digits = text.strip_suffix('\n')?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse::<f64>().ok().map(|ns| ns / 1e6)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rest {
    pub interval_ms: u64,
    pub after_quiet_ms: u64,
    pub ended_by_input: bool,
}

pub fn schedule(remote: bool, rest_gate: bool, remote_interval: Option<u64>) -> (u64, Option<Rest>) {
    if remote {
        return (
            remote_interval.unwrap_or(REMOTE_INTERVAL_MS),
            Some(Rest { interval_ms: REMOTE_REST_INTERVAL_MS, after_quiet_ms: REMOTE_REST_AFTER_QUIET_MS, ended_by_input: false }),
        );
    }
    let rest = rest_gate.then_some(Rest { interval_ms: REST_INTERVAL_MS, after_quiet_ms: REST_AFTER_QUIET_MS, ended_by_input: true });
    (LOCAL_INTERVAL_MS, rest)
}

#[derive(Default, Debug, PartialEq)]
pub struct Outcome {
    pub likely_sleep: bool,
}

pub struct Detector {
    active_ms: u64,
    interval_ms: u64,
    rest: Option<Rest>,
    quiet_ms: u64,
    input_seen: bool,
    last_wall: SystemTime,
    last_monotonic: Instant,
    last_resources: Option<(f64, i64)>,
    last_slack: Option<f64>,
    largest_slack: f64,
    total_stalls: u64,
    total_stall_ms: i64,
    total_monotonic_stall_ms: i64,
    total_late_within_slack: u64,
    listens_for_sigcont: bool,
    sigcont_seen: bool,
}

impl Detector {
    pub fn start(attribute_sigcont: bool) -> Option<Detector> {
        if crate::config::growthbook_feature(START_GATE) != Some(serde_json::Value::Bool(true)) {
            return None;
        }
        let remote = crate::env_registry::env_bool("CLAUDE_CODE_REMOTE");
        let rest_gate = !remote && crate::config::growthbook_feature(REST_GATE) != Some(serde_json::Value::Bool(false));
        let remote_interval = crate::env_registry::env_int("CLAUDE_CODE_REMOTE_STALL_CHECK_INTERVAL_MS").map(|ms| ms.max(0) as u64);
        let (active_ms, rest) = schedule(remote, rest_gate, remote_interval);
        let rest_note = rest.map(|rest| format!(", at rest {}ms", rest.interval_ms)).unwrap_or_default();
        crate::skills::debug_log_line(&format!("[event-loop-stall] detector started (interval={active_ms}ms{rest_note}, threshold={THRESHOLD_MS}ms)"));
        let slack = timer_slack_ms();
        Some(Detector {
            active_ms,
            interval_ms: active_ms,
            rest,
            quiet_ms: 0,
            input_seen: false,
            last_wall: SystemTime::now(),
            last_monotonic: Instant::now(),
            last_resources: resources(),
            last_slack: slack,
            largest_slack: 0.0,
            total_stalls: 0,
            total_stall_ms: 0,
            total_monotonic_stall_ms: 0,
            total_late_within_slack: 0,
            listens_for_sigcont: attribute_sigcont,
            sigcont_seen: false,
        })
    }

    pub fn note_sigcont(&mut self) {
        self.sigcont_seen = true;
    }

    pub fn note_input(&mut self, working: bool, slowest_write: Option<WriteSpan>) -> Outcome {
        self.input_seen = true;
        if self.rest.is_some_and(|rest| rest.ended_by_input) {
            return self.wake(working, slowest_write);
        }
        Outcome::default()
    }

    pub fn note_work(&mut self, slowest_write: Option<WriteSpan>) -> Outcome {
        if self.rest.is_some() {
            return self.wake(true, slowest_write);
        }
        Outcome::default()
    }

    fn wake(&mut self, working: bool, slowest_write: Option<WriteSpan>) -> Outcome {
        if self.interval_ms == self.active_ms {
            self.quiet_ms = 0;
            return Outcome::default();
        }
        self.tick(working, slowest_write)
    }

    pub fn poll(&mut self, working: bool, slowest_write: Option<WriteSpan>) -> Outcome {
        if self.last_monotonic.elapsed() < Duration::from_millis(self.interval_ms) {
            return Outcome::default();
        }
        self.tick(working, slowest_write)
    }

    fn tick(&mut self, working: bool, slowest_write: Option<WriteSpan>) -> Outcome {
        let interval = self.interval_ms as i64;
        let wall = SystemTime::now();
        let now = Instant::now();
        let slack = timer_slack_ms();
        let window_slack = slack.unwrap_or(0.0).max(self.last_slack.unwrap_or(0.0));
        self.largest_slack = self.largest_slack.max(window_slack);
        let resting = self.rest.is_some_and(|rest| rest.interval_ms == self.interval_ms);
        let used_slack = if resting && !self.input_seen { self.largest_slack } else { window_slack };
        let sample = resources();
        let monotonic_elapsed = now.duration_since(self.last_monotonic).as_secs_f64() * 1000.0;
        let expected = interval.min(monotonic_elapsed.round() as i64);
        let wall_elapsed = match wall.duration_since(self.last_wall) {
            Ok(after) => after.as_millis() as i64,
            Err(before) => -(before.duration().as_millis() as i64),
        };
        let cpu = match (sample, self.last_resources) {
            (Some((now_cpu, _)), Some((then_cpu, _))) => now_cpu - then_cpu,
            _ => f64::INFINITY,
        };
        let slack_known = slack.is_some() || self.last_slack.is_some();
        let classified = classify(wall_elapsed, monotonic_elapsed, expected, slack_known.then_some(used_slack), cpu);
        let sigcont = self.listens_for_sigcont.then_some(self.sigcont_seen);
        self.sigcont_seen = false;
        if classified.is_stall {
            self.total_stalls += 1;
            self.total_stall_ms += classified.wall_drift_ms.max(0);
            if classified.is_monotonic_stall {
                self.total_monotonic_stall_ms += classified.monotonic_stall_ms;
            }
            let deltas = match (sample, self.last_resources) {
                (Some((now_cpu, now_faults)), Some((then_cpu, then_faults))) => Some(((now_cpu - then_cpu).round() as i64, now_faults - then_faults)),
                _ => None,
            };
            let (blocked, last_write) = blocked_write(slowest_write, classified.is_monotonic_stall, self.last_monotonic, now, expected);
            let mut line = format!(
                "[event-loop-stall] blocked for {}ms monotonic (wall drift {}ms, clock jump {}ms, expected {interval}ms). Total stalls: {}, cumulative: {}ms monotonic / {}ms wall{} blocked_write={blocked}",
                classified.monotonic_stall_ms,
                classified.wall_drift_ms,
                classified.clock_jump_ms,
                self.total_stalls,
                self.total_monotonic_stall_ms,
                self.total_stall_ms,
                if classified.likely_sleep { " [likely sleep/wake]" } else { "" },
            );
            if let Some((ms, bytes)) = last_write {
                line.push_str(&format!(" last_write={ms}ms/{bytes}B"));
            }
            line.push_str(&format!(" sigcont={}", sigcont.map_or("n/a".to_string(), |seen| seen.to_string())));
            line.push_str(&format!(
                " timer_slack={}",
                classified.timer_slack_ms.map_or("n/a".to_string(), |slack| format!("{}ms", js_number(slack)))
            ));
            if let Some((cpu, faults)) = deltas {
                line.push_str(&format!(" cpu={cpu}ms majflt={faults}"));
            }
            crate::skills::debug_log_at("WARN", &line);
        }
        if classified.is_late_within_timer_slack {
            self.total_late_within_slack += 1;
        }
        self.last_wall = wall;
        self.last_monotonic = now;
        self.last_resources = sample;
        self.last_slack = slack;
        self.choose_period(working);
        self.input_seen = false;
        Outcome { likely_sleep: classified.likely_sleep }
    }

    fn choose_period(&mut self, working: bool) {
        let Some(rest) = self.rest else { return };
        if working || rest.ended_by_input && self.input_seen {
            self.arm(self.active_ms);
            return;
        }
        self.quiet_ms += self.interval_ms;
        if self.quiet_ms >= rest.after_quiet_ms {
            self.arm(rest.interval_ms);
        }
    }

    fn arm(&mut self, interval_ms: u64) {
        self.quiet_ms = 0;
        self.interval_ms = interval_ms;
    }

    pub fn late_within_timer_slack(&self) -> u64 {
        self.total_late_within_slack
    }
}

fn js_number(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e21 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stalls_allow_for_timer_slack_and_cpu() {
        let plain = classify(1300, 1300.0, 200, None, 0.0);
        assert!(plain.is_stall && plain.is_monotonic_stall && !plain.likely_sleep);
        assert_eq!((plain.wall_drift_ms, plain.monotonic_stall_ms, plain.clock_jump_ms), (1100, 1100, 0));
        let slack = classify(900, 900.0, 200, Some(300.0), 0.0);
        assert!(!slack.is_stall && slack.is_late_within_timer_slack);
        let slept = classify(8000, 200.0, 200, None, 0.0);
        assert!(slept.is_stall && !slept.is_monotonic_stall && slept.likely_sleep);
    }

    #[test]
    fn schedules_follow_the_session_kind() {
        assert_eq!(schedule(false, true, None), (200, Some(Rest { interval_ms: 1000, after_quiet_ms: 30_000, ended_by_input: true })));
        assert_eq!(schedule(false, false, None), (200, None));
        assert_eq!(schedule(true, true, Some(2000)).0, 2000);
    }
}
