use crossterm::event::{Event, MouseButton};

const SLOP: u16 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Press {
    button: MouseButton,
    column: u16,
    row: u16,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Release {
    Nothing,
    ClearSelection,
    Paste { primary: bool },
}

pub(super) fn press(button: MouseButton, column: u16, row: u16) -> Option<Press> {
    matches!(button, MouseButton::Right | MouseButton::Middle).then_some(Press { button, column, row })
}

pub(super) fn release(
    pending: Option<Press>,
    button: MouseButton,
    column: u16,
    row: u16,
    platform: &str,
    has_selection: bool,
    native_paste: bool,
) -> Release {
    let Some(press) = pending else {
        return Release::Nothing;
    };
    if (button != press.button && button != MouseButton::Left)
        || column.abs_diff(press.column) > SLOP
        || row.abs_diff(press.row) > SLOP
    {
        return Release::Nothing;
    }
    match press.button {
        MouseButton::Right if matches!(platform, "windows" | "wsl" | "linux") => {
            if has_selection {
                Release::ClearSelection
            } else if native_paste {
                Release::Nothing
            } else {
                Release::Paste { primary: false }
            }
        }
        MouseButton::Middle if platform == "linux" && !native_paste => Release::Paste { primary: true },
        _ => Release::Nothing,
    }
}

impl Press {
    pub(super) fn native_paste(self) -> bool {
        crate::runtime_env::var("TERM_PROGRAM").is_ok_and(|program| program == "vscode")
            || super::term_query::version_name().is_some_and(|name| name.starts_with("xterm.js"))
            || self.button == MouseButton::Middle && super::jediterm::is_jediterm()
    }
}

static PASTES: parking_lot::Mutex<Vec<String>> = parking_lot::Mutex::new(Vec::new());

pub(super) fn read(primary: bool) {
    std::thread::spawn(move || {
        let text = crate::terminal_io::clipboard::read_clipboard(primary);
        if !text.is_empty() {
            PASTES.lock().push(text);
        }
    });
}

pub(super) fn pending() -> bool {
    !PASTES.lock().is_empty()
}

pub(super) fn take() -> impl Iterator<Item = Event> {
    std::mem::take(&mut *PASTES.lock()).into_iter().map(Event::Paste)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn right() -> Option<Press> {
        press(MouseButton::Right, 10, 5)
    }

    #[test]
    fn a_right_release_near_the_press_pastes_the_clipboard() {
        for platform in ["linux", "windows", "wsl"] {
            assert_eq!(release(right(), MouseButton::Right, 11, 4, platform, false, false), Release::Paste { primary: false });
        }
        assert_eq!(release(right(), MouseButton::Right, 12, 5, "linux", false, false), Release::Nothing);
        assert_eq!(release(right(), MouseButton::Right, 10, 7, "linux", false, false), Release::Nothing);
        assert_eq!(release(right(), MouseButton::Right, 10, 5, "macos", false, false), Release::Nothing);
        assert_eq!(release(None, MouseButton::Right, 10, 5, "linux", false, false), Release::Nothing);
        assert_eq!(release(right(), MouseButton::Left, 10, 5, "linux", false, false), Release::Paste { primary: false });
        assert_eq!(release(right(), MouseButton::Middle, 10, 5, "linux", false, false), Release::Nothing);
    }

    #[test]
    fn a_right_release_clears_a_selection_and_leaves_xterm_js_alone() {
        assert_eq!(release(right(), MouseButton::Right, 10, 5, "linux", true, false), Release::ClearSelection);
        assert_eq!(release(right(), MouseButton::Right, 10, 5, "windows", true, true), Release::ClearSelection);
        assert_eq!(release(right(), MouseButton::Right, 10, 5, "linux", false, true), Release::Nothing);
    }

    #[test]
    fn native_middle_paste_does_not_request_a_second_clipboard_read() {
        let middle = press(MouseButton::Middle, 3, 3);
        for button in [MouseButton::Middle, MouseButton::Left] {
            assert_eq!(release(middle, button, 3, 3, "linux", false, true), Release::Nothing);
        }
    }

    #[test]
    fn a_middle_release_pastes_the_primary_selection_on_linux() {
        let middle = press(MouseButton::Middle, 3, 3);
        assert_eq!(release(middle, MouseButton::Middle, 3, 3, "linux", true, false), Release::Paste { primary: true });
        assert_eq!(release(middle, MouseButton::Middle, 3, 3, "windows", false, false), Release::Nothing);
        assert_eq!(release(middle, MouseButton::Middle, 5, 3, "linux", false, false), Release::Nothing);
        assert_eq!(press(MouseButton::Left, 3, 3), None);
    }
}
