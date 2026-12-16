use std::sync::Mutex;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent};

const WINDOW: Duration = Duration::from_millis(150);

static CLOCK: Mutex<(Option<Instant>, Option<Instant>)> = Mutex::new((None, None));

#[cfg_attr(not(unix), allow(dead_code))]
pub(super) fn note_resumed() {
    note_resumed_at(Instant::now());
}

#[cfg_attr(not(unix), allow(dead_code))]
fn note_resumed_at(now: Instant) {
    CLOCK.lock().unwrap_or_else(|error| error.into_inner()).0 = Some(now);
}

pub(super) fn refuses(key: &KeyEvent) -> bool {
    refuses_at(key, Instant::now())
}

fn refuses_at(key: &KeyEvent, now: Instant) -> bool {
    if key.code == KeyCode::Esc {
        return false;
    }
    let mut clock = CLOCK.lock().unwrap_or_else(|error| error.into_inner());
    let within = |at: Option<Instant>| at.is_some_and(|at| now.saturating_duration_since(at) < WINDOW);
    if within(clock.0) || within(clock.1) {
        clock.1 = Some(now);
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    #[test]
    fn just_after_fg_a_prompt_ignores_all_but_esc_until_the_keys_stop() {
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let start = Instant::now();
        note_resumed_at(start);
        assert!(refuses_at(&key(KeyCode::Char('1')), start + Duration::from_millis(100)));
        assert!(!refuses_at(&key(KeyCode::Esc), start + Duration::from_millis(100)));
        assert!(refuses_at(&key(KeyCode::Enter), start + Duration::from_millis(200)));
        assert!(!refuses_at(&key(KeyCode::Enter), start + Duration::from_millis(400)));
    }
}
