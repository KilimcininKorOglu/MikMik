use serde_json::Value;

use crate::keybindings as kb;

pub(super) fn effort_step_enabled(model: &str) -> bool {
    crate::model::supports_effort(model)
        && crate::effort_command::locked(model).is_none()
        && crate::effort_command::env_override().is_none()
        && matches!(crate::config::growthbook_feature("tengu_velvety_kay"), Some(Value::Bool(true)))
}

fn newline_hint() -> String {
    if shift_enter_native() {
        return "shift+enter for newline".to_string();
    }
    let used = crate::config::read_global_root().get("hasUsedBackslashReturn") == Some(&Value::Bool(true));
    if used { "\\ then enter to add a line" } else { "backslash (\\) then enter to add a line" }.to_string()
}

pub(super) fn shift_enter_native() -> bool {
    let terminal = crate::tips::terminal();
    let installed = || crate::config::read_global_root().get("shiftEnterKeyBindingInstalled") == Some(&Value::Bool(true));
    match terminal.as_deref() {
        Some("Apple_Terminal") if cfg!(target_os = "macos") => true,
        Some("ghostty" | "kitty" | "iTerm.app" | "WezTerm" | "WarpTerminal") => true,
        Some("vscode" | "cursor" | "windsurf" | "alacritty" | "zed") => installed(),
        _ => false,
    }
}

pub(super) fn columns(vim: bool, model: &str, panes: bool) -> [Vec<String>; 3] {
    let keep = |rows: Vec<String>| rows.into_iter().filter(|row| !row.is_empty()).collect::<Vec<_>>();
    let left = ["! for shell mode", "/ for commands", "@ for file paths", "/btw for side question"]
        .into_iter()
        .map(String::from)
        .collect();
    let mut middle = Vec::new();
    if !vim {
        middle.push(kb::key_hint("escape", "clear input").replacen(" to ", " twice to ", 1));
    }
    middle.push(kb::hint("chat:cycleMode", "Chat", "shift+tab", "cycle modes"));
    if effort_step_enabled(model) {
        middle.push(kb::effort_step_hint());
    }
    middle.push(kb::hint("app:toggleTranscript", "Global", "ctrl+o", "see full transcript"));
    middle.push(kb::hint("app:toggleTodos", "Global", "ctrl+t", "toggle tasks"));
    if panes {
        middle.push(kb::hint("abovePrompt:focus", "Chat", "ctrl+x tab", "focus next panel"));
        middle.push(kb::hint("pane:close", "Pane", "ctrl+x x", "close focused panel"));
    }
    middle.push(newline_hint());
    let mut right = vec![kb::hint("chat:undo", "Chat", "ctrl+_", "undo")];
    if !crate::bg_rv::background_session() {
        right.push(kb::key_hint("ctrl+z", "suspend"));
    }
    right.push(kb::hint("chat:imagePaste", "Chat", "ctrl+v", "paste images"));
    right.push(kb::hint("chat:modelPicker", "Chat", "alt+p", "switch model"));
    if crate::fast_mode::available() && crate::fast_mode::unavailable_text(crate::fast_mode::Ask::default()).is_none() {
        right.push(kb::hint("chat:fastMode", "Chat", "alt+o", "toggle fast mode"));
    }
    right.push(kb::hint("chat:stash", "Chat", "ctrl+s", "stash prompt"));
    right.push(kb::hint("chat:externalEditor", "Chat", "ctrl+g", "edit in $EDITOR"));
    if !matches!(crate::config::growthbook_feature("tengu_keybinding_customization_release"), Some(Value::Bool(false))) {
        right.push("/keybindings to customize".to_string());
    }
    [left, keep(middle), keep(right)]
}

pub(super) fn panel_rows(vim: bool, model: &str, panes: bool, width: u16) -> Vec<String> {
    let width = width as usize;
    let left = (width * 3 / 10).saturating_sub(2).clamp(1, 24);
    let middle = (width * 4 / 10).saturating_sub(1).clamp(1, 35);
    shaped_rows(vim, model, panes, left, middle, width.saturating_sub(2 + left + middle).max(1))
}

fn shaped_rows(vim: bool, model: &str, panes: bool, left_box: usize, middle_box: usize, right_box: usize) -> Vec<String> {
    let [left, middle, right] = columns(vim, model, panes);
    let wrap = |rows: &[String], cap: usize| -> Vec<String> {
        rows.iter().flat_map(|row| super::panel::wrap_under(row, cap.saturating_sub(1).max(2))).collect()
    };
    let (left, middle, right) = (wrap(&left, left_box), wrap(&middle, middle_box), wrap(&right, right_box));
    let count = left.len().max(middle.len()).max(right.len());
    (0..count)
        .map(|index| {
            let cell = |rows: &[String]| rows.get(index).cloned().unwrap_or_default();
            format!("  {:<left_box$}{:<middle_box$}{}", cell(&left), cell(&middle), cell(&right)).trim_end().to_string()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_name_the_default_bindings() {
        let [left, middle, right] = columns(false, "claude-haiku-5-5", false);
        assert_eq!(left.len(), 4);
        assert_eq!(middle[0], "esc twice to clear input");
        assert_eq!(middle[1], "shift+tab to cycle modes");
        assert!(middle.contains(&"ctrl+o to see full transcript".to_string()));
        assert_eq!(right[0], "ctrl+shift+_ to undo");
        assert!(right.contains(&"ctrl+s to stash prompt".to_string()));
        assert!(right.contains(&"ctrl+g to edit in $EDITOR".to_string()));
    }

    #[test]
    fn open_panel_adds_its_keys() {
        let [_, middle, _] = columns(false, "claude-haiku-5-5", true);
        let at = middle.iter().position(|row| row.ends_with("toggle tasks")).unwrap();
        assert_eq!(middle[at + 1], "ctrl+x tab to focus next panel");
        assert_eq!(middle[at + 2], "ctrl+x x to close focused panel");
    }

    #[test]
    fn vim_mode_drops_the_escape_clear_row() {
        let [_, middle, _] = columns(true, "claude-haiku-5-5", false);
        assert_eq!(middle[0], "shift+tab to cycle modes");
    }

    #[test]
    fn panel_layout_shrinks_columns_with_the_terminal() {
        let rows = panel_rows(false, "claude-haiku-5-5", false, 60);
        assert_eq!(rows[0], "  ! for shell     esc twice to clear     ctrl+shift+_ to");
        assert_eq!(rows[1], "  mode            input                  undo");
    }
}
