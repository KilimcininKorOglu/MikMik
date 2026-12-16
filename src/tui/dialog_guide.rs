use std::cell::Cell;
use std::time::{Duration, Instant};

use crossterm::event::KeyEvent;

pub(crate) const WINDOW: Duration = Duration::from_millis(800);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Escape<'a> {
    Cancel,
    Close,
    Named(&'a str),
    Unnamed,
}

pub(crate) fn second_press(key: &str, exits: bool, escape: Escape) -> Option<String> {
    let verb = match escape {
        _ if exits => "exit",
        Escape::Unnamed => return None,
        Escape::Cancel => "cancel",
        Escape::Close => "close",
        Escape::Named(verb) => verb,
    };
    Some(format!("Press {key} again to {verb}"))
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Presses {
    armed: [Option<Instant>; 2],
    shown: Option<(Instant, &'static str)>,
}

impl Presses {
    pub(crate) fn press(&mut self, key: &KeyEvent, now: Instant) -> Option<bool> {
        let (index, name) = match crate::keybindings::action(key, &["Global"]).as_deref() {
            Some("app:interrupt") => (0, "Ctrl-C"),
            Some("app:exit") => (1, "Ctrl-D"),
            _ => return None,
        };
        if self.armed[index].is_some_and(|at| now.duration_since(at) < WINDOW) {
            *self = Presses::default();
            return Some(true);
        }
        self.armed[index] = Some(now);
        self.shown = Some((now, name));
        Some(false)
    }

    pub(crate) fn pending(&self) -> Option<&'static str> {
        self.shown.filter(|(at, _)| super::frame_clock::within(*at, WINDOW)).map(|(_, name)| name)
    }

    #[cfg(test)]
    fn shown(&self, now: Instant) -> Option<&'static str> {
        self.shown.filter(|(at, _)| now.duration_since(*at) < WINDOW).map(|(_, name)| name)
    }
}

thread_local! {
    static PRESSES: Cell<(&'static str, Presses)> = const { Cell::new(("", Presses { armed: [None; 2], shown: None })) };
}

pub(crate) fn press(key: &KeyEvent, owner: &'static str) -> Option<bool> {
    PRESSES.with(|cell| {
        let (held, mut presses) = cell.get();
        if held != owner {
            presses = Presses::default();
        }
        let fired = presses.press(key, Instant::now());
        if fired.is_some() {
            cell.set((owner, presses));
        }
        fired
    })
}

pub(crate) fn pending() -> Option<&'static str> {
    PRESSES.with(|cell| cell.get().1.pending())
}

pub(crate) fn guide(hints: String, escape: Escape) -> String {
    pending().and_then(|key| second_press(key, false, escape)).unwrap_or(hints)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyModifiers};

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    #[test]
    fn the_second_press_row_names_the_dialogs_escape() {
        assert_eq!(second_press("Ctrl-C", false, Escape::Cancel).as_deref(), Some("Press Ctrl-C again to cancel"));
        assert_eq!(second_press("Ctrl-C", false, Escape::Close).as_deref(), Some("Press Ctrl-C again to close"));
        assert_eq!(second_press("Ctrl-D", false, Escape::Named("go back")).as_deref(), Some("Press Ctrl-D again to go back"));
        assert_eq!(second_press("Ctrl-C", false, Escape::Unnamed), None);
        assert_eq!(second_press("Ctrl-C", true, Escape::Unnamed).as_deref(), Some("Press Ctrl-C again to exit"));
    }

    #[test]
    fn a_second_press_inside_the_window_fires() {
        let start = Instant::now();
        let mut presses = Presses::default();
        assert_eq!(presses.press(&KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE), start), None);
        assert_eq!(presses.press(&ctrl('c'), start), Some(false));
        assert_eq!(presses.shown(start), Some("Ctrl-C"));
        assert_eq!(presses.press(&ctrl('d'), start + Duration::from_millis(100)), Some(false));
        assert_eq!(presses.shown(start + Duration::from_millis(100)), Some("Ctrl-D"));
        assert_eq!(presses.press(&ctrl('c'), start + Duration::from_millis(700)), Some(true));
        assert_eq!(presses.shown(start + Duration::from_millis(700)), None);
        assert_eq!(presses.press(&ctrl('c'), start + Duration::from_millis(800)), Some(false));
        assert_eq!(presses.press(&ctrl('c'), start + Duration::from_millis(1700)), Some(false));
        assert_eq!(presses.shown(start + Duration::from_millis(2600)), None);
    }
}
