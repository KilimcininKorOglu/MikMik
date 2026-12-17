use crossterm::event::{MouseButton, MouseEventKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Full,
    Scroll,
    Off,
}

pub(crate) fn mode() -> Mode {
    mode_from(
        crate::env_registry::env_tri("CLAUDE_CODE_DISABLE_MOUSE"),
        crate::env_registry::env_tri("CLAUDE_CODE_DISABLE_MOUSE_CLICKS"),
    )
}

fn mode_from(disable: Option<bool>, disable_clicks: Option<bool>) -> Mode {
    match (disable, disable_clicks) {
        (Some(true), _) => Mode::Off,
        (Some(false), _) | (None, Some(false) | None) => Mode::Full,
        (None, Some(true)) => Mode::Scroll,
    }
}

pub(crate) fn on(mode: Mode) -> &'static str {
    #[cfg(windows)]
    let windows_terminal = crate::runtime_env::var_os("WT_SESSION").is_some_and(|value| !value.is_empty());
    #[cfg(not(windows))]
    let windows_terminal = false;
    tracking(mode, windows_terminal)
}

fn tracking(mode: Mode, windows_terminal: bool) -> &'static str {
    match mode {
        // Older Windows Terminal can keep button tracking in preference
        // to all-motion tracking if both modes are enabled.
        Mode::Full if windows_terminal => "\x1b[?1003h\x1b[?1006h",
        Mode::Full => "\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h",
        Mode::Scroll => "\x1b[?1000h\x1b[?1006h",
        Mode::Off => "",
    }
}

pub(crate) fn dropped(mode: Mode, kind: MouseEventKind) -> bool {
    mode == Mode::Scroll
        && matches!(kind, MouseEventKind::Down(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left) | MouseEventKind::Drag(MouseButton::Left))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_opt_out_picks_its_tracking_sequence() {
        assert_eq!(mode_from(None, None), Mode::Full);
        assert_eq!(mode_from(None, Some(true)), Mode::Scroll);
        assert_eq!(mode_from(None, Some(false)), Mode::Full);
        assert_eq!(mode_from(Some(true), Some(false)), Mode::Off);
        assert_eq!(mode_from(Some(false), Some(true)), Mode::Full);
        assert_eq!(tracking(Mode::Full, false), "\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h");
        assert_eq!(on(Mode::Scroll), "\x1b[?1000h\x1b[?1006h");
        assert_eq!(on(Mode::Off), "");
    }

    #[test]
    fn windows_terminal_hover_enables_all_motion_without_button_only_modes() {
        assert_eq!(tracking(Mode::Full, true), "\x1b[?1003h\x1b[?1006h");
        assert_eq!(tracking(Mode::Scroll, true), "\x1b[?1000h\x1b[?1006h");
        assert_eq!(tracking(Mode::Off, true), "");
    }

    #[test]
    fn wheel_only_mode_drops_the_left_button_and_keeps_the_rest() {
        let left = [MouseEventKind::Down(MouseButton::Left), MouseEventKind::Up(MouseButton::Left), MouseEventKind::Drag(MouseButton::Left)];
        assert!(left.iter().all(|kind| dropped(Mode::Scroll, *kind)));
        assert!(left.iter().all(|kind| !dropped(Mode::Full, *kind)));
        for kept in [MouseEventKind::ScrollUp, MouseEventKind::ScrollDown, MouseEventKind::Down(MouseButton::Right), MouseEventKind::Up(MouseButton::Middle)] {
            assert!(!dropped(Mode::Scroll, kept));
        }
    }
}
