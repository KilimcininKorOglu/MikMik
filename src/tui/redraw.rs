use std::sync::atomic::{AtomicBool, Ordering};

static REQUESTED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ClearKey {
    Repaint,
    DropTranscript,
}

pub(super) fn on_clear_key(fullscreen: bool) -> ClearKey {
    if fullscreen {
        REQUESTED.store(true, Ordering::SeqCst);
        ClearKey::Repaint
    } else {
        ClearKey::DropTranscript
    }
}

pub(super) fn take() -> bool {
    REQUESTED.swap(false, Ordering::SeqCst)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fullscreen_clear_keys_repaint_once_and_keep_the_transcript() {
        assert_eq!(on_clear_key(false), ClearKey::DropTranscript);
        assert_eq!(on_clear_key(true), ClearKey::Repaint);
        assert!(take(), "the loop repaints");
        assert!(!take(), "once");
    }
}
