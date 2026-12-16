use std::ops::Range;
use std::time::Instant;

use super::history_search::PASTE_REF;
use super::notifications::{Notification, Priority};
use super::{App, InputState};

struct Gone {
    chars: Range<usize>,
    id: usize,
    label: &'static str,
}

fn placeholders(input: &InputState) -> Vec<Gone> {
    if input.gone_pastes.is_empty() {
        return Vec::new();
    }
    PASTE_REF
        .captures_iter(&input.text)
        .filter_map(|found| {
            let whole = found.get(0)?;
            if whole.as_str().starts_with("[Image") {
                return None;
            }
            let id = found[2].parse::<usize>().ok()?;
            if !input.gone_pastes.contains(&id) {
                return None;
            }
            let start = input.text[..whole.start()].chars().count();
            let chars = start..start + whole.as_str().chars().count();
            if input.pastes.iter().any(|paste| paste.start < chars.end && chars.start < paste.end) {
                return None;
            }
            let label = if whole.as_str().starts_with("[...Truncated text") { "Truncated text" } else { "Pasted text" };
            Some(Gone { chars, id, label })
        })
        .collect()
}

fn notice(gone: &[Gone]) -> String {
    let mut names: Vec<String> = Vec::new();
    for item in gone {
        let name = format!("{} #{}", item.label, item.id);
        if !names.contains(&name) {
            names.push(name);
        }
    }
    let list = names.join(", ");
    if names.len() == 1 {
        format!("{list} is no longer available and was removed from the prompt")
    } else {
        format!("{list} are no longer available and were removed from the prompt")
    }
}

fn stripped(text: &str, gone: &[Gone]) -> String {
    text.chars()
        .enumerate()
        .filter(|(index, _)| !gone.iter().any(|item| item.chars.contains(index)))
        .map(|(_, ch)| ch)
        .collect()
}

fn strip(input: &mut InputState, gone: &[Gone]) {
    input.text = stripped(&input.text, gone);
    let before = |at: usize| gone.iter().filter(|item| item.chars.end <= at).map(|item| item.chars.len()).sum::<usize>();
    for paste in &mut input.pastes {
        let shift = before(paste.start);
        paste.start -= shift;
        paste.end -= shift;
    }
    let inside = gone.iter().find(|item| item.chars.start < input.cursor && input.cursor < item.chars.end);
    let base = inside.map_or(input.cursor, |item| item.chars.start);
    input.cursor = base - before(base);
    let removed: Vec<usize> = gone.iter().map(|item| item.id).collect();
    input.gone_pastes.retain(|id| !removed.contains(id));
}

pub(super) fn settle(app: &mut App) -> bool {
    let gone = placeholders(&app.input);
    if gone.is_empty() {
        return true;
    }
    app.notifications.add(Notification::text("pasted-text-unavailable", notice(&gone), None, Priority::Immediate), Instant::now());
    if stripped(&app.input.text, &gone).trim().is_empty() || app.shell.is_bash() || app.input.text.trim_start().starts_with('/') {
        return false;
    }
    strip(&mut app.input, &gone);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gone_placeholders_come_out_and_are_named_once() {
        let mut input = InputState::from_history(
            "fix [Pasted text #1 +3 lines] and [Pasted text #2] then [Pasted text #1 +3 lines]".into(),
            &serde_json::json!({
                "1": {"id": 1, "type": "text", "content": "", "unavailable": true},
                "2": {"id": 2, "type": "text", "content": "kept"},
            }),
        );
        let gone = placeholders(&input);
        assert_eq!(gone.len(), 2);
        assert_eq!(notice(&gone), "Pasted text #1 is no longer available and was removed from the prompt");
        strip(&mut input, &gone);
        assert_eq!(input.text, "fix  and [Pasted text #2] then ");
        assert_eq!(input.resolved_text(), "fix  and kept then ");
        assert!(input.gone_pastes.is_empty());
    }

    #[test]
    fn several_names_read_in_the_plural() {
        let gone = [
            Gone { chars: 0..1, id: 1, label: "Pasted text" },
            Gone { chars: 2..3, id: 4, label: "Truncated text" },
        ];
        assert_eq!(notice(&gone), "Pasted text #1, Truncated text #4 are no longer available and were removed from the prompt");
    }
}
