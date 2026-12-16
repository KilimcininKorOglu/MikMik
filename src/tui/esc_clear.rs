use std::time::{Duration, Instant};

const CLEAR_WINDOW: Duration = Duration::from_millis(800);
const HINT_VISIBLE: Duration = Duration::from_millis(1000);

pub(super) const HINT: &str = "esc again to clear";

const REWIND_WINDOW: Duration = Duration::from_millis(800);

#[derive(Default)]
pub(super) struct EscClear {
    armed_at: Option<Instant>,
    armed_rewind: Option<Instant>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Press {
    Arm,
    Clear,
}

impl EscClear {
    pub(super) fn press(&mut self, now: Instant) -> Press {
        match self.armed_at {
            Some(at) if now.saturating_duration_since(at) <= CLEAR_WINDOW => {
                self.armed_at = None;
                Press::Clear
            }
            _ => {
                self.armed_at = Some(now);
                Press::Arm
            }
        }
    }

    pub(super) fn press_rewind(&mut self, now: Instant) -> bool {
        match self.armed_rewind {
            Some(at) if now.saturating_duration_since(at) <= REWIND_WINDOW => {
                self.armed_rewind = None;
                true
            }
            _ => {
                self.armed_rewind = Some(now);
                false
            }
        }
    }

    pub(super) fn disarm(&mut self) {
        self.armed_at = None;
        self.armed_rewind = None;
    }

    pub(super) fn hint(&self) -> bool {
        self.armed_at.is_some_and(|at| super::frame_clock::within(at, HINT_VISIBLE))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_esc_on_an_empty_prompt_opens_rewind() {
        let mut clear = EscClear::default();
        let at = Instant::now();
        assert!(!clear.press_rewind(at));
        assert!(clear.press_rewind(at + Duration::from_millis(400)));
    }

    #[test]
    fn a_late_second_esc_rearms() {
        let mut clear = EscClear::default();
        let at = Instant::now();
        assert!(!clear.press_rewind(at));
        assert!(!clear.press_rewind(at + Duration::from_millis(2000)));
        assert!(clear.press_rewind(at + Duration::from_millis(2400)));
    }
}
