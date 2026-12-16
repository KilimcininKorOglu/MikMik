use std::time::{Duration, Instant};

const HOURLY: usize = 3;
const HOUR: Duration = Duration::from_secs(3600);
pub(crate) const DAILY: usize = 24 * HOURLY;
const DAY: Duration = Duration::from_secs(24 * 3600);
const HEALTHY_AFTER: Duration = Duration::from_secs(600);
const RECOVERY_ATTEMPTS: u32 = 3;
const REMINT_BASE_MS: u64 = 30_000;
const REMINT_CAP_MS: u64 = 300_000;
const REMINT_FLOOR_MS: u64 = 5_000;
pub(crate) const REMINT_ATTEMPTS: u32 = 14;

pub(crate) const UNREACHABLE_FOR_30_MINUTES: &str = "could not reach the Remote Control server for about 30 minutes";
pub(crate) const KEPT_DROPPING: &str = "the connection to the Remote Control server kept dropping after each reconnect";

pub(crate) fn dropped_daily() -> String {
    format!("the connection to the Remote Control server dropped more than {DAILY} times in 24 hours")
}

pub(crate) fn patience() -> bool {
    crate::flags::on("tengu_bridge_recovery_patience")
}

pub(crate) fn recoverable(code: u16) -> bool {
    match code {
        4094 => crate::flags::on("tengu_bridge_auth_revive"),
        401 | 4091 | 4093 => true,
        _ => false,
    }
}

pub(crate) fn needs_oauth_refresh(code: u16) -> bool {
    matches!(code, 401 | 4094)
}

pub(crate) fn remint_cap(code: u16, patience: bool) -> Option<u32> {
    (code == 4093 && patience).then_some(REMINT_ATTEMPTS)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Charge {
    Charged,
    HourlyExhausted,
    DailyExhausted,
}

#[derive(Debug, Default)]
pub(crate) struct Budget {
    charges: Vec<Instant>,
    healthy_since: Option<Instant>,
}

impl Budget {
    pub(crate) fn charge(&mut self, now: Instant, patience: bool) -> Charge {
        self.charges.retain(|at| now.saturating_duration_since(*at) < DAY);
        if patience && self.charges.len() >= DAILY {
            return Charge::DailyExhausted;
        }
        let healthy_since = self.healthy_since;
        let recent = self
            .charges
            .iter()
            .filter(|at| now.saturating_duration_since(**at) < HOUR && (!patience || healthy_since.is_none_or(|since| **at >= since)))
            .count();
        if recent >= HOURLY {
            return Charge::HourlyExhausted;
        }
        self.charges.push(now);
        Charge::Charged
    }

    pub(crate) fn note_healthy_beat(&mut self, now: Instant) {
        if self.charges.last().is_some_and(|last| now.saturating_duration_since(*last) >= HEALTHY_AFTER) {
            self.healthy_since = Some(now);
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Close {
    Recover,
    Exhausted { detail: String, auth: bool },
    Terminal,
}

#[derive(Debug, Default)]
pub(crate) struct Recovery {
    attempts: u32,
    credential_failures: u32,
    pub(crate) refused_again: u32,
    budget: Budget,
}

impl Recovery {
    pub(crate) fn on_close(&mut self, code: u16, recoverable: bool, now: Instant, patience: bool) -> Close {
        if !recoverable {
            return Close::Terminal;
        }
        if self.attempts >= RECOVERY_ATTEMPTS {
            crate::skills::debug_log_line(&format!("[remote-bridge] {code} recovery exhausted after {} attempts", self.attempts));
            return Close::Exhausted { detail: format!("Transport recovery exhausted (code {code})"), auth: false };
        }
        if code == 4094 {
            if self.credential_failures >= RECOVERY_ATTEMPTS {
                crate::skills::debug_log_line(&format!(
                    "[remote-bridge] worker-credential recovery exhausted after {} attempts with no successful heartbeat between them",
                    self.credential_failures
                ));
                return Close::Exhausted { detail: "Transport recovery exhausted (worker credential failures)".into(), auth: true };
            }
            self.credential_failures += 1;
        }
        if code == 4093 {
            let exhausted = match self.budget.charge(now, patience) {
                Charge::Charged => None,
                Charge::HourlyExhausted => Some((1, KEPT_DROPPING.to_string())),
                Charge::DailyExhausted => Some((24, dropped_daily())),
            };
            if let Some((window, detail)) = exhausted {
                crate::skills::debug_log_line(&format!("[remote-bridge] heartbeat recovery budget exhausted ({window}h window)"));
                return Close::Exhausted { detail, auth: false };
            }
        }
        self.attempts += 1;
        Close::Recover
    }

    pub(crate) fn connected(&mut self) {
        self.attempts = 0;
    }

    pub(crate) fn healthy_beat(&mut self, now: Instant) {
        self.credential_failures = 0;
        self.budget.note_healthy_beat(now);
    }
}

pub(crate) fn remint_delay(attempt: u32, random: f64) -> Duration {
    let step = REMINT_BASE_MS.saturating_mul(1u64 << attempt.saturating_sub(1).min(16)).min(REMINT_CAP_MS);
    Duration::from_millis(((random * step as f64) as u64).max(REMINT_FLOOR_MS))
}

pub(crate) fn jittered(attempt: u32, base_ms: u64, cap_ms: u64, random: f64) -> Duration {
    let step = base_ms.saturating_mul(1u64 << attempt.saturating_sub(1).min(16)).min(cap_ms) as f64;
    Duration::from_millis((step + step * 0.25 * (2.0 * random - 1.0)).max(0.0) as u64)
}

pub(crate) fn random() -> f64 {
    let bytes = *uuid::Uuid::new_v4().as_bytes();
    u64::from_be_bytes([0, 0, bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5]]) as f64 / (1u64 << 48) as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heartbeat_recoveries_are_held_to_three_an_hour_and_seventy_two_a_day() {
        let start = Instant::now();
        let minute = Duration::from_secs(60);
        let mut budget = Budget::default();
        for n in 0..3 {
            assert_eq!(budget.charge(start + minute * n, true), Charge::Charged);
        }
        assert_eq!(budget.charge(start + minute * 3, true), Charge::HourlyExhausted);
        assert_eq!(budget.charge(start + HOUR + minute, true), Charge::Charged);

        let mut patient = Budget::default();
        let mut impatient = Budget::default();
        for n in 0..3 {
            patient.charge(start + minute * n, true);
            impatient.charge(start + minute * n, false);
        }
        patient.note_healthy_beat(start + minute * 5);
        assert_eq!(patient.charge(start + minute * 6, true), Charge::HourlyExhausted, "nine minutes is too soon");
        patient.note_healthy_beat(start + minute * 12);
        impatient.note_healthy_beat(start + minute * 12);
        assert_eq!(patient.charge(start + minute * 13, true), Charge::Charged);
        assert_eq!(impatient.charge(start + minute * 13, false), Charge::HourlyExhausted);

        let mut daily = Budget::default();
        for n in 0..72u32 {
            assert_eq!(daily.charge(start + Duration::from_secs(1100) * n, true), Charge::Charged, "charge {n}");
            daily.note_healthy_beat(start + Duration::from_secs(1100) * n + Duration::from_secs(600));
        }
        assert_eq!(daily.charge(start + Duration::from_secs(1100) * 72, true), Charge::DailyExhausted);
        assert_eq!(dropped_daily(), "the connection to the Remote Control server dropped more than 72 times in 24 hours");
    }

    #[test]
    fn a_close_is_recovered_until_its_limits_and_then_fails_with_the_reference_wording() {
        let now = Instant::now();
        let mut recovery = Recovery::default();
        assert_eq!(recovery.on_close(4090, false, now, true), Close::Terminal);
        for _ in 0..3 {
            assert_eq!(recovery.on_close(401, true, now, true), Close::Recover);
        }
        assert_eq!(
            recovery.on_close(401, true, now, true),
            Close::Exhausted { detail: "Transport recovery exhausted (code 401)".into(), auth: false }
        );
        let mut recovery = Recovery::default();
        for n in 0..3 {
            assert_eq!(recovery.on_close(4093, true, now + Duration::from_secs(n), true), Close::Recover);
            recovery.connected();
        }
        assert_eq!(
            recovery.on_close(4093, true, now + Duration::from_secs(5), true),
            Close::Exhausted { detail: KEPT_DROPPING.into(), auth: false }
        );
        let mut recovery = Recovery::default();
        for _ in 0..3 {
            assert_eq!(recovery.on_close(4094, true, now, true), Close::Recover);
            recovery.connected();
        }
        assert_eq!(
            recovery.on_close(4094, true, now, true),
            Close::Exhausted { detail: "Transport recovery exhausted (worker credential failures)".into(), auth: true }
        );
        recovery.healthy_beat(now);
        assert_eq!(recovery.on_close(4094, true, now, true), Close::Recover);
    }

    #[test]
    fn the_remint_wait_doubles_from_thirty_seconds_to_five_minutes_with_a_five_second_floor() {
        assert_eq!(remint_delay(1, 0.0), Duration::from_secs(5));
        assert_eq!(remint_delay(1, 0.5), Duration::from_secs(15));
        assert_eq!(remint_delay(3, 0.5), Duration::from_secs(60));
        assert_eq!(remint_delay(9, 0.999_999), Duration::from_millis(299_999));
        assert_eq!(jittered(1, 2000, 20_000, 0.5), Duration::from_secs(2));
        assert_eq!(jittered(5, 2000, 20_000, 0.0), Duration::from_secs(15));
        assert_eq!(remint_cap(4093, true), Some(14));
        assert_eq!(remint_cap(4093, false), None);
        assert_eq!(remint_cap(401, true), None);
    }
}
