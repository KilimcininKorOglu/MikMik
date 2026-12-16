use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Answer {
    Stay,
    Yes,
    No,
}

pub(super) fn key(yes: &mut bool, key: &KeyEvent) -> Answer {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Enter => {
            if *yes {
                Answer::Yes
            } else {
                Answer::No
            }
        }
        KeyCode::Esc => Answer::No,
        // `select:previous`/`select:next`: Yes is the first row and No the
        // last; Down on No does nothing (`onDownFromLastItem` is a no-op).
        KeyCode::Up => {
            *yes = true;
            Answer::Stay
        }
        KeyCode::Down => {
            *yes = false;
            Answer::Stay
        }
        KeyCode::Char('p') if ctrl => {
            *yes = true;
            Answer::Stay
        }
        KeyCode::Char('n') if ctrl => {
            *yes = false;
            Answer::Stay
        }
        KeyCode::Home | KeyCode::End | KeyCode::PageUp | KeyCode::PageDown => {
            *yes = false;
            Answer::Stay
        }
        KeyCode::Char(_) if !ctrl => {
            *yes = false;
            Answer::Stay
        }
        _ => Answer::Stay,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn jump_keys_and_typed_characters_land_on_no() {
        for code in [KeyCode::Home, KeyCode::End, KeyCode::PageUp, KeyCode::PageDown, KeyCode::Char('y'), KeyCode::Char('1'), KeyCode::Char(' ')] {
            let mut yes = true;
            assert_eq!(key(&mut yes, &press(code)), Answer::Stay, "{code:?}");
            assert!(!yes, "{code:?} should focus No");
        }
    }

    #[test]
    fn arrows_move_without_wrapping_and_enter_answers_the_focus() {
        let mut yes = false;
        assert_eq!(key(&mut yes, &press(KeyCode::Down)), Answer::Stay);
        assert!(!yes, "Down on No stays on No");
        key(&mut yes, &press(KeyCode::Up));
        assert!(yes);
        key(&mut yes, &press(KeyCode::Up));
        assert!(yes, "Up on Yes stays on Yes");
        assert_eq!(key(&mut yes, &press(KeyCode::Tab)), Answer::Stay);
        assert!(yes, "Tab does nothing");
        assert_eq!(key(&mut yes, &press(KeyCode::Enter)), Answer::Yes);
        key(&mut yes, &KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL));
        assert_eq!(key(&mut yes, &press(KeyCode::Enter)), Answer::No);
        let mut yes = true;
        assert_eq!(key(&mut yes, &press(KeyCode::Esc)), Answer::No);
    }
}
