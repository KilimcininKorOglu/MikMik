use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::misc_panels::MiscPanel;
use super::{memory_panel, App, SubmissionOrigin, UiItem};
use crate::permissions::Mode;
use crate::tui::markdown::Theme;

const ENABLED: &str = "Turned on plan mode";
pub(super) const ALREADY_NO_PLAN: &str = "Already in plan mode. No plan written yet.";
pub(super) const DIALOG_TITLE: &str = "Current Plan";
pub(super) const OPEN_HINT: &str = "\"/plan open\"";
pub(super) const OPEN_HINT_TAIL: &str = " to edit this plan in ";
pub(super) const OPENED: &str = "Opened plan in editor";
pub(super) const OPEN_FAILED: &str = "Couldn't open the plan in the editor";

pub(super) struct Dialog {
    path: PathBuf,
    content: String,
    editor: Option<String>,
}

impl Dialog {
    pub(super) fn key(&self, key: KeyEvent) -> bool {
        key.code == KeyCode::Esc
    }

    pub(super) fn lines(&self, width: usize, accent: ratatui::style::Color, theme: &Theme) -> Vec<Line<'static>> {
        let mut out = vec![
            Line::default(),
            Line::from(vec![
                Span::raw("  "),
                Span::styled(
                    self.path.display().to_string(),
                    Style::default().fg(accent).add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(vec![
                Span::raw("  "),
                Span::styled(DIALOG_TITLE, Style::default().add_modifier(Modifier::BOLD)),
            ]),
            Line::default(),
        ];
        for row in self.content.lines() {
            for wrapped in super::misc_panels::wrap(row, width.saturating_sub(4).max(1)) {
                out.push(Line::from(vec![Span::raw("  "), Span::raw(wrapped)]));
            }
        }
        if let Some(editor) = &self.editor {
            out.push(Line::default());
            out.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(OPEN_HINT, theme.dim_style()),
                Span::styled(OPEN_HINT_TAIL, theme.dim_style()),
                Span::styled(editor.clone(), theme.dim_style().add_modifier(Modifier::BOLD)),
            ]));
        }
        out.push(Line::default());
        out.push(super::misc_panels::hint("esc to close", theme));
        out
    }
}

pub(super) async fn command(app: &mut App, args: &str, echo: &str) {
    let entering = app.mode != Mode::Plan;
    if entering {
        set_plan_mode(app);
        crate::tips::record_plan_mode_use();
    }
    let argument = args.trim();
    if entering && !argument.is_empty() && argument != "open" && argument != "share" {
        let text = ENABLED.to_string();
        record_query(app, args, &text, argument);
        app.items.push(UiItem::CommandResult(text));
        let command = format!(
            "<command-name>/plan</command-name>\n            <command-message>plan</command-message>\n            <command-args>{args}</command-args>"
        );
        let stdout = format!("<local-command-stdout>{ENABLED}</local-command-stdout>");
        app.submit_blocks(echo.to_string(), vec![command, stdout, argument.to_string()], SubmissionOrigin::CommandQuery, None);
        return;
    }
    let first = argument.split_whitespace().next().unwrap_or("");
    let Some(path) = plan_path(app) else {
        app.items.push(UiItem::CommandResult(if entering { ENABLED } else { ALREADY_NO_PLAN }.into()));
        app.repin();
        return;
    };
    if first == "open" {
        let text = match open_in_editor(&path) {
            Ok(()) => format!("{OPENED}: {}", path.display()),
            Err(_) => OPEN_FAILED.to_string(),
        };
        let text = if path.exists() { text } else { OPEN_FAILED.to_string() };
        memory_panel::record_local(app, "plan", &text);
        app.items.push(UiItem::CommandResult(text));
        app.repin();
        return;
    }
    let content = std::fs::read_to_string(&path).unwrap_or_default();
    if content.trim().is_empty() {
        app.items.push(UiItem::CommandResult(if entering { ENABLED } else { ALREADY_NO_PLAN }.into()));
        app.repin();
        return;
    }
    app.misc_panel = Some(MiscPanel::Plan(Dialog { path, content, editor: editor_name() }));
    app.repin();
}

fn set_plan_mode(app: &mut App) {
    crate::turn_reminders::note_mode(app.mode, Mode::Plan);
    let previous = std::mem::replace(&mut app.mode, Mode::Plan);
    {
        let mut policy = app.rt.policy.lock().unwrap_or_else(|error| error.into_inner());
        policy.mode = Mode::Plan;
        policy.plan_return = Some(previous);
        policy.settle_auto_strip();
    }
    if let Ok(mut guard) = app.rt.session.lock() {
        if let Some(session) = guard.as_mut() {
            session.set_permission_mode("plan");
        }
    }
}

pub(super) fn plan_path(app: &App) -> Option<PathBuf> {
    Some(app.rt.session.lock().ok()?.as_mut()?.ensure_plan_path(None))
}

fn record_query(app: &mut App, args: &str, text: &str, meta: &str) {
    let error = match app.rt.session.lock() {
        Ok(mut guard) => guard
            .as_mut()
            .and_then(|session| session.record_interactive_command_query("plan", args, text, meta).err()),
        Err(_) => None,
    };
    if let Some(error) = error {
        app.push_notice(format!("Could not record /plan in the session transcript: {error}"));
    }
}

fn editor_name() -> Option<String> {
    let visual = crate::runtime_env::var("VISUAL").ok();
    let editor = crate::runtime_env::var("EDITOR").ok();
    editor_name_from(visual.as_deref().or(editor.as_deref()))
}

fn editor_name_from(value: Option<&str>) -> Option<String> {
    let editor = value.filter(|value| !value.trim().is_empty())?;
    Some(super::prompt_editor::program_name(editor))
}

fn open_in_editor(path: &Path) -> Result<(), String> {
    let Some((editor, _)) = memory_panel::editor() else {
        return Err("no editor".into());
    };
    let words = crate::platform::shell::editor_words(&editor);
    let (program, args) = words.split_first().ok_or("no editor")?;
    crate::platform::command(program)
        .args(args)
        .arg(path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_open_hint_reads_as_the_footer() {
        let hint = format!("{OPEN_HINT}{OPEN_HINT_TAIL}code");
        assert_eq!(hint, "\"/plan open\" to edit this plan in code");
    }

    // `/plan` sets aside the allow rules auto mode sets aside, unless the
    // session was in bypassPermissions mode (2.1.346, paired `tuis.sh`:
    // `tuiE-default-python:allow=Bash(python3:*)` asks,
    // `tuiD-bypassPermissions-python:allow=Bash(python3:*)` runs).
    #[test]
    fn plan_entered_by_command_sets_aside_rules_unless_from_bypass() {
        let cwd = std::env::temp_dir().join(format!("plan-command-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        for (from, kept) in [(Mode::Default, false), (Mode::BypassPermissions, true)] {
            let (mut app, _events) = App::for_test(&cwd);
            app.mode = from;
            {
                let mut policy = app.rt.policy.lock().unwrap();
                policy.mode = from;
                policy.model = "claude-opus-4-8".into();
                policy.add_rule(&crate::permissions::Decision::Allow, "Bash(python3:*)".into(), "userSettings");
            }
            set_plan_mode(&mut app);
            let policy = app.rt.policy.lock().unwrap();
            assert_eq!(policy.plan_return, Some(from));
            assert_eq!(policy.allow.iter().any(|rule| rule.raw == "Bash(python3:*)"), kept, "{from:?}");
        }
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn the_editor_name_drops_its_arguments_and_folders() {
        assert_eq!(editor_name_from(Some("/usr/bin/code --wait")), Some("code".to_string()));
        assert_eq!(editor_name_from(None), None);
    }
}
