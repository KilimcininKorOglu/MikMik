use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use tokio::sync::oneshot;

use super::markdown::Theme;
use super::App;

const USAGE: &str = "Usage: /tui <classic|fullscreen>";
const JUST_SWITCHED: &str = "CLAUDE_CODE_TUI_JUST_SWITCHED";
const NOT_SENT: &str = "egcouldntcopytext";
const SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(5000);
const MAX_REASON_CHARS: usize = 2000;
const SWITCH_PAUSE: std::time::Duration = std::time::Duration::from_millis(32);
const FEEDBACK_LABEL: &str = "To help us make fullscreen mode better, what made you switch back?";

fn label(renderer: &str) -> &str {
    if renderer == "default" { "classic" } else { renderer }
}

#[derive(Debug, PartialEq, Eq)]
enum Plan {
    Reply(String),
    Keep(String),
    SaveAndReply(&'static str, String),
    SaveAndRelaunch(&'static str),
}

struct Session {
    fullscreen: bool,
    saved: Option<String>,
    background: bool,
    screen_reader: bool,
    tasks_running: bool,
    crash_auto_off: Option<bool>,
}

fn plan(arg: &str, session: &Session) -> Plan {
    let wanted = arg.trim().to_lowercase();
    let wanted = if wanted == "classic" { "default".to_string() } else { wanted };
    let current = if session.fullscreen { "fullscreen" } else { "default" };
    if wanted.is_empty() {
        let note = match session.crash_auto_off {
            Some(true) => " (fullscreen was turned off on this machine after it repeatedly failed to start; /tui fullscreen retries)",
            Some(false) => " (a fullscreen launch on this machine didn't finish starting last time; /tui fullscreen retries)",
            None => "",
        };
        return Plan::Reply(format!("Current renderer: {}{note}. {USAGE}", label(current)));
    }
    let target: &'static str = match wanted.as_str() {
        "default" => "default",
        "fullscreen" => "fullscreen",
        _ => return Plan::Reply(format!("Unknown renderer \"{wanted}\". {USAGE}")),
    };
    if session.background {
        return Plan::SaveAndReply(target, format!(
            "Saved. Background sessions always use the fullscreen renderer while attached; the {} renderer will apply to sessions started directly with `claude`.",
            label(target)
        ));
    }
    if session.screen_reader {
        return Plan::Reply("Screen-reader mode always uses the classic renderer, so the tui setting has no effect while it is active.".into());
    }
    let matches = (target == "fullscreen") == session.fullscreen;
    let already = format!("Already using the {} renderer.", label(target));
    if matches && session.saved.as_deref() == Some(target) {
        return Plan::Keep(already);
    }
    if matches {
        return Plan::SaveAndReply(target, already);
    }
    if session.tasks_running {
        return Plan::Reply("Cannot switch renderers while work is running in the background \u{2014} wait for it to finish (or stop it via /tasks), then run /tui again.".into());
    }
    Plan::SaveAndRelaunch(target)
}

pub(super) fn relaunch_failed(why: &str) -> String {
    format!("Couldn't switch renderers \u{2014} {why}. The setting was saved; restart Claude Code to apply it.")
}

fn clear_boot_strikes() {
    let root = crate::config::read_global_root();
    if root.get("fullscreenAutoDisabled").is_some() || root.get("fullscreenBootStrikes").is_some() {
        crate::config::set_global_path(&["fullscreenAutoDisabled"], None);
        crate::config::set_global_path(&["fullscreenBootStrikes"], None);
    }
}

fn just_switched(fullscreen: bool) -> Option<&'static str> {
    match crate::runtime_env::var(JUST_SWITCHED).as_deref() {
        Ok("fullscreen") if fullscreen => Some("fullscreen"),
        Ok("default") if !fullscreen => Some("default"),
        _ => None,
    }
}

pub(super) fn switched_lines(fullscreen: bool, theme: &Theme) -> Vec<Line<'static>> {
    let dim = theme.dim_style();
    match just_switched(fullscreen) {
        Some("fullscreen") => {
            let success = Style::default().fg(theme.success);
            let mut lines = vec![Line::from(vec![
                Span::raw("  "),
                Span::styled("\u{2714} ", success),
                Span::styled("Using flicker-free rendering", success),
                Span::styled(" \u{b7} if you want to go back, use /tui classic", dim),
            ])];
            for tip in [
                "Click to move your cursor in the text input".to_string(),
                "Click to expand collapsed tool results".to_string(),
                "By default, text auto-copies when you select it (/config to change)".to_string(),
                format!(
                    "Hold {} while selecting to use your terminal's native copy instead",
                    crate::terminal_io::clipboard::native_selection_modifier()
                ),
            ] {
                lines.push(Line::from(Span::styled(format!("    \u{b7} {tip}"), dim)));
            }
            lines
        }
        Some(_) => vec![Line::from(Span::styled("  Switched back to the classic renderer", dim))],
        None => Vec::new(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct OptOutFields {
    from_entry_path: &'static str,
    bounce: bool,
}

impl OptOutFields {
    fn asked(target: &str, saved_already: bool, entry: &'static str, just_switched: Option<&str>, may_ask: impl FnOnce() -> bool) -> Option<OptOutFields> {
        let bounce = just_switched == Some("fullscreen") && target == "default";
        (target == "default" && !saved_already && (bounce || matches!(entry, "gb_on" | "settings_on")) && may_ask())
            .then_some(OptOutFields { from_entry_path: entry, bounce })
    }

    fn report_fields(&self) -> serde_json::Map<String, serde_json::Value> {
        let revert_kind = if self.bounce || self.from_entry_path == "gb_on" { "same_session" } else { "later_session" };
        let mut fields = serde_json::Map::new();
        fields.insert("tui_optout".into(), true.into());
        fields.insert("from_entry_path".into(), self.from_entry_path.into());
        fields.insert("bounce".into(), self.bounce.into());
        fields.insert("revert_kind".into(), revert_kind.into());
        fields
    }
}

pub(super) struct OptOut {
    fields: OptOutFields,
    text: Vec<char>,
    cursor: usize,
    switching: Option<oneshot::Receiver<()>>,
}

impl OptOut {
    fn reason(text: &str) -> Option<&str> {
        let folded: String = text.to_lowercase().chars().filter(char::is_ascii_lowercase).collect();
        (!text.is_empty() && folded != NOT_SENT).then_some(text)
    }

    fn key(&mut self, key: KeyEvent) -> Option<String> {
        if self.switching.is_some() {
            return None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => return Some(String::new()),
            KeyCode::Enter if key.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) => {
                self.text.insert(self.cursor, '\n');
                self.cursor += 1;
            }
            KeyCode::Enter => return Some(self.text.iter().collect::<String>().trim().to_string()),
            KeyCode::Char('u') if ctrl => {
                self.text.drain(..self.cursor);
                self.cursor = 0;
            }
            KeyCode::Char('k') if ctrl => self.text.truncate(self.cursor),
            KeyCode::Char('a') if ctrl => self.cursor = 0,
            KeyCode::Char('e') if ctrl => self.cursor = self.text.len(),
            KeyCode::Char(ch) if !ctrl => {
                self.text.insert(self.cursor, ch);
                self.cursor += 1;
            }
            KeyCode::Backspace if self.cursor > 0 => {
                self.cursor -= 1;
                self.text.remove(self.cursor);
            }
            KeyCode::Delete if self.cursor < self.text.len() => {
                self.text.remove(self.cursor);
            }
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(self.text.len()),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.text.len(),
            _ => {}
        }
        None
    }

    pub(super) fn switching(&self) -> bool {
        self.switching.is_some()
    }

    pub(super) fn lines(&self, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let dim = Style::default().fg(theme.dim);
        if self.switching.is_some() {
            return vec![Line::from(vec![Span::raw(" "), Span::styled("Switching back to the classic renderer\u{2026}", dim)])];
        }
        let mut out = vec![
            Line::from("\u{2500}".repeat(width)),
            Line::from(vec![Span::raw("  "), Span::styled("Fullscreen feedback", Style::default().add_modifier(Modifier::BOLD))]),
            Line::default(),
        ];
        for row in super::wrap_words(FEEDBACK_LABEL, width.saturating_sub(4).max(1)) {
            out.push(Line::from(vec![Span::raw("  "), Span::raw(row)]));
        }
        let mut row: Vec<Span<'static>> = vec![Span::raw("  "), Span::styled(">", dim), Span::raw(" ")];
        let mut run = String::new();
        for (index, &ch) in self.text.iter().enumerate() {
            if index == self.cursor {
                row.push(Span::raw(std::mem::take(&mut run)));
                let shown = if ch == '\n' { " ".to_string() } else { ch.to_string() };
                row.push(Span::styled(shown, Style::default().add_modifier(Modifier::REVERSED)));
            } else if ch != '\n' {
                run.push(ch);
            }
            if ch == '\n' {
                row.push(Span::raw(std::mem::take(&mut run)));
                out.push(Line::from(std::mem::take(&mut row)));
                row = vec![Span::raw("    ")];
            }
        }
        row.push(Span::raw(run));
        if self.cursor == self.text.len() {
            row.push(Span::styled(" ", Style::default().add_modifier(Modifier::REVERSED)));
        }
        out.push(Line::from(row));
        out.push(Line::default());
        out.push(Line::from(vec![Span::raw("  "), Span::styled("Enter to send \u{b7} Esc to skip", dim)]));
        out
    }
}

impl App {
    pub(super) fn tui_command(&mut self, args: &str) {
        let saved = crate::config::read_config_root().get("tui").and_then(serde_json::Value::as_str).map(str::to_string);
        let session = Session {
            fullscreen: self.fullscreen,
            saved,
            background: crate::runtime_env::var("CLAUDE_CODE_SESSION_KIND").as_deref() == Ok("bg"),
            screen_reader: crate::terminal_setup::screen_reader(),
            tasks_running: self.tasks_block_switch(),
            crash_auto_off: (super::fullscreen_reason() == "crash_auto_off").then(super::boot_canary::turned_off_here),
        };
        let (target, reply) = match plan(args, &session) {
            Plan::Reply(text) => return self.push_system(text),
            Plan::Keep(text) => {
                clear_boot_strikes();
                return self.push_system(text);
            }
            Plan::SaveAndReply(target, text) => (target, Some(text)),
            Plan::SaveAndRelaunch(target) => (target, None),
        };
        // `so = vse()`: how fullscreen came on, read before the save.
        let entry = super::fullscreen_reason();
        let saved = crate::config::transact_user_settings(|object| {
            object.insert("tui".into(), serde_json::Value::String(target.into()));
            Ok(())
        });
        if let Err(error) = saved {
            return self.push_system(format!("Couldn't save this setting: {error}"));
        }
        clear_boot_strikes();
        if let Some(text) = reply {
            return self.push_system(text);
        }
        let just_switched = crate::runtime_env::var(JUST_SWITCHED).ok();
        let asked = OptOutFields::asked(target, session.saved.as_deref() == Some(target), entry, just_switched.as_deref(), || {
            !crate::config::analytics_disabled() && crate::feedback::gate::post_available()
        });
        if let Some(fields) = asked {
            self.misc_panel = Some(super::misc_panels::MiscPanel::TuiFeedback(OptOut { fields, text: Vec::new(), cursor: 0, switching: None }));
            self.repin();
            return;
        }
        self.relaunch_renderer(target);
    }

    pub(super) fn tasks_block_switch(&self) -> bool {
        self.rt.running_tasks().iter().any(|task| !matches!(task.task_type.as_str(), "remote_agent" | "dream"))
    }

    fn relaunch_renderer(&mut self, target: &'static str) {
        if let Some(refusal) = super::login_dialog::relaunch_refusal() {
            return self.push_system(relaunch_failed(&refusal));
        }
        super::login_dialog::restart_on_session(self, vec![
            (JUST_SWITCHED, Some(target.to_string())),
            ("CLAUDE_CODE_TUI_ASKED", Some(target.to_string())),
            ("CLAUDE_CODE_NO_FLICKER", None),
            ("CLAUDE_CODE_DISABLE_ALTERNATE_SCREEN", None),
            ("CLAUDE_CODE_FORCE_FULLSCREEN_UPSELL", None),
        ]);
    }

    pub(super) fn tui_feedback_key(&mut self, key: KeyEvent) {
        let Some(super::misc_panels::MiscPanel::TuiFeedback(dialog)) = self.misc_panel.as_mut() else { return };
        let Some(answer) = dialog.key(key) else { return };
        let (done, switching) = oneshot::channel();
        dialog.switching = Some(switching);
        let reason = OptOut::reason(&answer).map(str::to_string);
        let fields = dialog.fields.report_fields();
        let rt = self.rt.clone();
        tokio::spawn(async move {
            let pause = tokio::time::sleep(SWITCH_PAUSE);
            if let Some(reason) = reason {
                // Analytics are left out; a failed send still switches back.
                let _ = crate::feedback::send::post_fields(&rt, &reason, fields, Some(MAX_REASON_CHARS), SEND_TIMEOUT).await;
            }
            pause.await;
            let _ = done.send(());
        });
        self.repin();
    }

    pub(super) fn service_tui_feedback(&mut self) {
        let Some(super::misc_panels::MiscPanel::TuiFeedback(dialog)) = self.misc_panel.as_mut() else { return };
        let Some(switching) = dialog.switching.as_mut() else { return };
        if matches!(switching.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
            return;
        }
        self.misc_panel = None;
        self.repin();
        if self.tasks_block_switch() {
            return self.push_system(format!(
                "Staying on the current renderer \u{2014} work is now running in the background. The {} renderer is saved for the next start.",
                label("default")
            ));
        }
        self.relaunch_renderer("default");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(fullscreen: bool, saved: Option<&str>) -> Session {
        Session { fullscreen, saved: saved.map(str::to_string), background: false, screen_reader: false, tasks_running: false, crash_auto_off: None }
    }
    #[test]
    fn tui_switches_by_restarting_and_refuses_what_a_restart_cannot_carry() {
        let classic = session(false, None);
        assert_eq!(plan("", &classic), Plan::Reply("Current renderer: classic. Usage: /tui <classic|fullscreen>".into()));
        assert_eq!(plan(" Fancy ", &classic), Plan::Reply("Unknown renderer \"fancy\". Usage: /tui <classic|fullscreen>".into()));
        assert_eq!(plan("default", &classic), Plan::SaveAndReply("default", "Already using the classic renderer.".into()));
        assert_eq!(plan("CLASSIC", &session(false, Some("default"))), Plan::Keep("Already using the classic renderer.".into()));
        assert_eq!(plan("fullscreen", &classic), Plan::SaveAndRelaunch("fullscreen"));
        assert_eq!(plan("classic", &session(true, Some("fullscreen"))), Plan::SaveAndRelaunch("default"));
        let busy = Session { tasks_running: true, ..session(false, None) };
        assert_eq!(plan("fullscreen", &busy), Plan::Reply("Cannot switch renderers while work is running in the background \u{2014} wait for it to finish (or stop it via /tasks), then run /tui again.".into()));
        let background = Session { background: true, ..session(true, None) };
        assert_eq!(plan("classic", &background), Plan::SaveAndReply("default", "Saved. Background sessions always use the fullscreen renderer while attached; the classic renderer will apply to sessions started directly with `claude`.".into()));
        let reader = Session { screen_reader: true, ..session(false, None) };
        assert_eq!(plan("fullscreen", &reader), Plan::Reply("Screen-reader mode always uses the classic renderer, so the tui setting has no effect while it is active.".into()));
        assert_eq!(relaunch_failed("launcher gone"), "Couldn't switch renderers \u{2014} launcher gone. The setting was saved; restart Claude Code to apply it.");
        let crashed = Session { crash_auto_off: Some(false), ..classic };
        assert_eq!(plan("", &crashed), Plan::Reply("Current renderer: classic (a fullscreen launch on this machine didn't finish starting last time; /tui fullscreen retries). Usage: /tui <classic|fullscreen>".into()));
        let tripped = Session { crash_auto_off: Some(true), ..session(false, None) };
        assert_eq!(plan("", &tripped), Plan::Reply("Current renderer: classic (fullscreen was turned off on this machine after it repeatedly failed to start; /tui fullscreen retries). Usage: /tui <classic|fullscreen>".into()));
    }

    #[test]
    fn switching_back_asks_why_only_for_a_fullscreen_the_user_did_not_just_save() {
        let ask = || true;
        let gb = OptOutFields::asked("default", false, "gb_on", None, ask).expect("gb_on asks");
        assert_eq!(serde_json::Value::Object(gb.report_fields()), serde_json::json!({
            "tui_optout": true, "from_entry_path": "gb_on", "bounce": false, "revert_kind": "same_session",
        }));
        let settings = OptOutFields::asked("default", false, "settings_on", None, ask).expect("settings_on asks");
        assert_eq!(settings.report_fields()["revert_kind"], "later_session");
        let bounce = OptOutFields::asked("default", false, "env_on", Some("fullscreen"), ask).expect("a bounce asks");
        assert_eq!(bounce.report_fields()["bounce"], true);
        assert_eq!(bounce.report_fields()["revert_kind"], "same_session");
        assert_eq!(OptOutFields::asked("default", false, "env_on", None, ask), None);
        assert_eq!(OptOutFields::asked("default", true, "gb_on", None, ask), None);
        assert_eq!(OptOutFields::asked("fullscreen", false, "gb_on", None, ask), None);
        assert_eq!(OptOutFields::asked("default", false, "gb_on", None, || false), None);
    }

    #[test]
    fn the_feedback_field_answers_once_with_the_trimmed_reason() {
        let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let mut dialog = OptOut { fields: OptOutFields { from_entry_path: "gb_on", bounce: false }, text: Vec::new(), cursor: 0, switching: None };
        for ch in " too slow".chars() {
            assert_eq!(dialog.key(press(KeyCode::Char(ch))), None);
        }
        assert_eq!(dialog.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT)), None);
        assert_eq!(dialog.key(press(KeyCode::Char('x'))), None);
        assert_eq!(dialog.key(press(KeyCode::Enter)).as_deref(), Some("too slow\nx"));
        assert_eq!(dialog.key(press(KeyCode::Esc)).as_deref(), Some(""));
        assert_eq!(OptOut::reason(""), None);
        assert_eq!(OptOut::reason("EG: couldn't copy text!"), None);
        assert_eq!(OptOut::reason("too slow"), Some("too slow"));
    }
}
