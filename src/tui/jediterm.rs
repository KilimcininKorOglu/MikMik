use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyCode, KeyModifiers, MouseEventKind};

const ARROW_AFTER_WHEEL: Duration = Duration::from_millis(75);
const REVERSAL: Duration = Duration::from_millis(250);
const GESTURE_GAP: Duration = Duration::from_millis(200);

static JEDITERM: LazyLock<bool> =
    LazyLock::new(|| crate::runtime_env::var("TERMINAL_EMULATOR").is_ok_and(|value| value == "JetBrains-JediTerm"));

pub(super) fn is_jediterm() -> bool {
    *JEDITERM
}

#[derive(Default)]
struct Input {
    last_wheel: Option<Instant>,
    last_wheel_down: Option<Instant>,
    bug_confirmed: bool,
    notified: bool,
    trackpad_gesture: bool,
    pending_arrow_boost: u32,
}

static INPUT: Mutex<Input> = Mutex::new(Input {
    last_wheel: None,
    last_wheel_down: None,
    bug_confirmed: false,
    notified: false,
    trackpad_gesture: false,
    pending_arrow_boost: 0,
});

fn within(since: Option<Instant>, now: Instant, span: Duration) -> bool {
    since.is_some_and(|at| now.saturating_duration_since(at) < span)
}

pub(super) fn take_trackpad_boost() -> Option<u32> {
    if !*JEDITERM {
        return None;
    }
    let mut input = INPUT.lock().unwrap_or_else(|error| error.into_inner());
    input.trackpad_gesture.then(|| std::mem::take(&mut input.pending_arrow_boost))
}

impl Input {
    fn confirmed(&mut self) -> bool {
        if !self.bug_confirmed
            && (crate::runtime_env::var_os("INTELLIJ_TERMINAL_COMMAND_BLOCKS_REWORKED").is_some()
                || crate::runtime_env::var_os("INTELLIJ_TERMINAL_COMMAND_BLOCKS").is_some())
        {
            self.bug_confirmed = true;
        }
        self.bug_confirmed
    }

    fn correct(&mut self, batch: &mut Vec<Event>, now: Instant) -> bool {
        let mut notify = false;
        batch.retain_mut(|event| match event {
            Event::Mouse(mouse) if matches!(mouse.kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown) => {
                if !within(self.last_wheel, now, GESTURE_GAP) {
                    self.last_wheel_down = None;
                    self.trackpad_gesture = false;
                    self.pending_arrow_boost = 0;
                }
                self.last_wheel = Some(now);
                if mouse.kind == MouseEventKind::ScrollDown {
                    self.last_wheel_down = Some(now);
                } else if within(self.last_wheel_down, now, REVERSAL) && self.confirmed() {
                    mouse.kind = MouseEventKind::ScrollDown;
                }
                true
            }
            Event::Key(key)
                if matches!(key.code, KeyCode::Up | KeyCode::Down)
                    && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT)
                    && within(self.last_wheel, now, ARROW_AFTER_WHEEL) =>
            {
                notify |= !std::mem::replace(&mut self.notified, true);
                self.bug_confirmed = true;
                self.trackpad_gesture = true;
                self.pending_arrow_boost += 1;
                false
            }
            _ => true,
        });
        notify
    }
}

pub(super) fn correct(batch: &mut Vec<Event>, now: Instant) -> bool {
    *JEDITERM && INPUT.lock().unwrap_or_else(|error| error.into_inner()).correct(batch, now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEvent, MouseEvent};

    fn wheel(down: bool) -> Event {
        let kind = if down { MouseEventKind::ScrollDown } else { MouseEventKind::ScrollUp };
        Event::Mouse(MouseEvent { kind, column: 0, row: 0, modifiers: KeyModifiers::NONE })
    }

    fn key(code: KeyCode, modifiers: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(code, modifiers))
    }

    #[test]
    fn arrows_riding_a_wheel_scroll_are_dropped_and_announced_once() {
        let mut input = Input::default();
        let start = Instant::now();
        let mut batch = vec![wheel(true), key(KeyCode::Down, KeyModifiers::NONE), key(KeyCode::Down, KeyModifiers::SHIFT)];
        assert!(input.correct(&mut batch, start));
        assert_eq!(batch, vec![wheel(true), key(KeyCode::Down, KeyModifiers::SHIFT)]);
        let mut again = vec![key(KeyCode::Up, KeyModifiers::NONE)];
        assert!(!input.correct(&mut again, start + Duration::from_millis(50)));
        assert!(again.is_empty());
        let mut later = vec![key(KeyCode::Up, KeyModifiers::NONE)];
        assert!(!input.correct(&mut later, start + Duration::from_millis(80)));
        assert_eq!(later, vec![key(KeyCode::Up, KeyModifiers::NONE)]);
    }

    #[test]
    fn a_reversed_wheel_reads_as_down_only_once_the_bug_is_confirmed() {
        let mut input = Input::default();
        let start = Instant::now();
        let mut batch = vec![wheel(true), wheel(false)];
        input.correct(&mut batch, start);
        if !input.bug_confirmed {
            assert_eq!(batch, vec![wheel(true), wheel(false)]);
        }
        input.bug_confirmed = true;
        let mut batch = vec![wheel(true)];
        input.correct(&mut batch, start + Duration::from_millis(100));
        let mut reversed = vec![wheel(false)];
        input.correct(&mut reversed, start + Duration::from_millis(200));
        assert_eq!(reversed, vec![wheel(true)]);
        let mut fresh = vec![wheel(false)];
        input.correct(&mut fresh, start + Duration::from_millis(700));
        assert_eq!(fresh, vec![wheel(false)]);
    }
}
