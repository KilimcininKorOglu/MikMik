use std::time::{Duration, Instant};

const GAP: Duration = Duration::from_millis(400);

#[derive(Debug)]
pub(super) struct Activation {
    armed: bool,
    last_input: Option<Instant>,
    focused_at: Option<Instant>,
}

impl Default for Activation {
    fn default() -> Self {
        Activation { armed: true, last_input: None, focused_at: None }
    }
}

impl Activation {
    pub(super) fn focus(&mut self, focused: bool, now: Instant) {
        if focused {
            self.focused_at = Some(now);
        }
        if !focused || self.last_input.is_none_or(|at| now.saturating_duration_since(at) >= GAP) {
            self.armed = true;
        }
    }

    pub(super) fn consume(&mut self, now: Instant) -> bool {
        self.last_input = Some(now);
        std::mem::replace(&mut self.armed, false)
    }

    pub(super) fn press(&mut self, now: Instant) -> bool {
        self.consume(now) && self.focused_at.is_some_and(|at| now.saturating_duration_since(at) < GAP)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_first_press_soon_after_focus_activates_the_window() {
        let start = Instant::now();
        let mut activation = Activation::default();
        assert!(!activation.press(start), "no focus report yet");
        activation.focus(false, start);
        activation.focus(true, start + Duration::from_millis(1000));
        assert!(activation.press(start + Duration::from_millis(1100)));
        assert!(!activation.press(start + Duration::from_millis(1200)), "the latch is spent");

        let mut late = Activation::default();
        late.focus(true, start);
        assert!(!late.press(start + GAP), "too long after the focus report");

        let mut typed = Activation::default();
        typed.focus(true, start);
        typed.consume(start + Duration::from_millis(10));
        assert!(!typed.press(start + Duration::from_millis(50)), "a key spent the latch");
        typed.focus(true, start + Duration::from_millis(100));
        assert!(!typed.press(start + Duration::from_millis(150)));
        typed.focus(false, start + Duration::from_millis(200));
        typed.focus(true, start + Duration::from_millis(250));
        assert!(typed.press(start + Duration::from_millis(300)));
    }
}
