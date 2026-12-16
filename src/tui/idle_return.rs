use std::time::{Duration, Instant};

use super::notifications::{Notification, Priority, Segment, Tone};

pub(super) const KEY: &str = "idle-return-hint";

const STAYS: Duration = Duration::from_millis(2_147_483_647);

#[derive(Default)]
pub(super) struct IdleReturn {
    due: Option<Instant>,
}

fn token_threshold() -> i64 {
    crate::env_registry::env_int("CLAUDE_CODE_IDLE_TOKEN_THRESHOLD").unwrap_or(100_000)
}

fn idle_after() -> Duration {
    let minutes = crate::env_registry::env_int("CLAUDE_CODE_IDLE_THRESHOLD_MINUTES").unwrap_or(75);
    Duration::from_millis(u64::try_from(minutes.saturating_mul(60_000)).unwrap_or(0))
}

impl IdleReturn {
    pub(super) fn turn_ended(&mut self, now: Instant, tokens: u64) {
        self.due = (i64::try_from(tokens).unwrap_or(i64::MAX) >= token_threshold()).then(|| now.checked_add(idle_after())).flatten();
    }

    pub(super) fn turn_started(&mut self) {
        self.due = None;
    }

    pub(super) fn due(&self) -> Option<Instant> {
        self.due
    }

    pub(super) fn poll(&mut self, now: Instant, has_messages: bool, tokens: u64) -> Option<Notification> {
        if !self.due.is_some_and(|due| now >= due) {
            return None;
        }
        self.due = None;
        has_messages.then(|| hint(tokens))
    }
}

pub(super) fn hint(tokens: u64) -> Notification {
    let run = |text: String, tone: Option<Tone>| Segment { text, dim: tone.is_none(), tone, bold: false };
    Notification::segments(
        KEY,
        vec![
            run("new task? ".into(), None),
            run("/clear".into(), Some(Tone::Suggestion)),
            run(" to save ".into(), None),
            run(format!("{} tokens", crate::goal::compact_count(tokens)), Some(Tone::Suggestion)),
        ],
        Priority::Medium,
    )
    .timeout(STAYS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_large_conversation_left_idle_is_offered_clear() {
        let start = Instant::now();
        let mut idle = IdleReturn::default();
        idle.turn_ended(start, 99_999);
        assert!(idle.poll(start + Duration::from_secs(80 * 60), true, 99_999).is_none());
        idle.turn_ended(start, 123_456);
        assert!(idle.poll(start + Duration::from_secs(74 * 60), true, 123_456).is_none());
        let note = idle.poll(start + Duration::from_secs(75 * 60), true, 123_456).expect("hint");
        assert_eq!(note.plain(), "new task? /clear to save 123.5k tokens");
        assert_eq!(note.key, KEY);
        assert!(idle.poll(start + Duration::from_secs(90 * 60), true, 123_456).is_none());
        idle.turn_ended(start, 200_000);
        idle.turn_started();
        assert!(idle.poll(start + Duration::from_secs(90 * 60), true, 200_000).is_none());
        assert_eq!(hint(100_000).plain(), "new task? /clear to save 100k tokens");
    }
}
