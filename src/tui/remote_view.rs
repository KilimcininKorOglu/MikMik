use std::time::Instant;

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use serde_json::Value;

use super::markdown::Theme;
use super::{assistant_header, misc_panels, restored_records, App, UiItem};
use crate::cloud_viewer::{Control, Link, Update, Viewer, NOT_DELIVERED};
use crate::permissions::Mode;

pub(super) struct ModePush {
    mode: Mode,
    fallback: Mode,
    outcome: tokio::sync::oneshot::Receiver<Control>,
}

fn mode_title(mode: Mode) -> &'static str {
    match mode {
        Mode::Default | Mode::Manual => "Manual",
        Mode::Plan => "Plan",
        Mode::AcceptEdits => "Accept edits",
        Mode::BypassPermissions => "Bypass Permissions",
        Mode::DontAsk => "Don't Ask",
        Mode::Auto => "Auto",
    }
}

pub(super) fn mode_push_notice(mode: Mode, outcome: &Control, link_up: bool) -> Option<(&'static str, String)> {
    let reason = match outcome {
        Control::Answered(_) => return None,
        Control::Refused(reason) => reason.as_str(),
        Control::TimedOut(_) => "",
    };
    if reason == NOT_DELIVERED {
        return Some(("remote-permission-mode-rejected", format!("Couldn't reach the cloud session to switch to {} mode", mode.as_str())));
    }
    let unreachable = reason.contains("Cannot send:")
        || reason.ends_with("not connected")
        || reason.ends_with("Disconnected")
        || reason.ends_with("Connection to remote lost");
    if unreachable && !link_up {
        return Some((
            "remote-permission-mode-unsynced",
            "Couldn't reach the cloud session \u{2014} permission mode may be out of sync \u{b7} shift+tab to retry".to_string(),
        ));
    }
    Some(("remote-permission-mode-rejected", format!("Remote session couldn't switch to {} mode", mode_title(mode))))
}

pub(super) fn notice_lines(text: &str, width: u16, theme: &Theme, lines: &mut Vec<Line<'static>>) {
    if !lines.is_empty() {
        lines.push(Line::from(""));
    }
    let warning = Style::default().fg(theme.warning);
    let mut first = true;
    for paragraph in text.split('\n') {
        for row in misc_panels::wrap_ansi(paragraph, (width as usize).saturating_sub(10).max(1), false) {
            let gutter = if first { Span::styled("\u{23fa} ", warning) } else { Span::raw("  ") };
            first = false;
            lines.push(Line::from(vec![gutter, Span::styled(row, warning)]));
        }
    }
}

pub(super) fn history_items(history: &[Value], model: &str) -> Vec<UiItem> {
    if history.is_empty() {
        return Vec::new();
    }
    restored_records(history, &[], model, &crate::tui::timefmt::Clock::current(), false).into_iter().skip(1).collect()
}

const REMOTE_COMMANDS: &[&str] = &[
    "add-dir", "autocompact", "btw", "bug", "changelog", "clear", "color", "compact", "config", "context", "copy", "diff",
    "effort", "exit", "export", "fast", "feedback", "focus", "help", "hooks", "keybindings", "login", "mcp",
    "memory", "mobile", "model", "permissions", "plan", "plugin", "powerup", "recap", "release-notes",
    "reload-plugins", "reload-skills", "rename", "rewind", "sandbox", "session", "skills", "status", "tasks",
    "terminal-setup", "theme", "usage", "workflows",
];

const LOCAL_SKILLS: &[&str] = &["doctor", "fewer-permission-prompts", "insights", "statusline"];

pub(super) fn menu_allows(name: &str, skill: bool) -> bool {
    let name = name.trim_start_matches('/');
    if skill {
        !LOCAL_SKILLS.contains(&name)
    } else {
        REMOTE_COMMANDS.contains(&name)
    }
}

const OPEN_ANOTHER: &str = "run /exit, then `mikmik --cloud <session-id>` to open another one (ids are listed at claude.ai/code)";

fn unavailable_why(name: &str) -> Option<&'static str> {
    Some(match name {
        "ide" => "the session runs in a cloud container that can't reach your IDE",
        "resume" | "continue" => OPEN_ANOTHER,
        "statusline" => "run it in a local `mikmik` session; the status line it sets up shows in cloud terminals too",
        "workflows" => "/tasks lists running workflows",
        "artifacts" => "once this session has an artifact, choose \u{29c9} under the prompt (arrow keys, then Enter)",
        _ => return None,
    })
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum SlashRefusal {
    Notice(String),
    Feedback { key: String, text: String },
}

fn cloud_session_id(id: &str) -> bool {
    let rest = id.strip_prefix("session_").or_else(|| id.strip_prefix("cse_"));
    rest.is_some_and(|rest| !rest.is_empty()) && id.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}

fn compat_id(id: &str) -> String {
    id.strip_prefix("cse_").map_or_else(|| id.to_string(), |rest| format!("session_{rest}"))
}

pub(super) fn slash_refusal(raw: &str, session_id: &str, doctor_off: bool) -> Option<SlashRefusal> {
    let typed = raw.trim().strip_prefix('/')?.split(char::is_whitespace).next()?;
    let row = crate::commands::registry_row(crate::commands::canonical(typed))?;
    if menu_allows(row.name, matches!(row.group, crate::commands::CommandGroup::Skill)) {
        return None;
    }
    let teleport = (matches!(typed, "teleport" | "tp") && !crate::policy_limits::tainted("ldr") && cloud_session_id(session_id)).then(|| {
        format!("/{typed} isn't available in cloud sessions. To continue on your computer, run this in a shell: mikmik --teleport {}", compat_id(session_id))
    });
    let doctor = (matches!(typed, "doctor" | "checkup") && !doctor_off)
        .then(|| format!("/{typed} isn't available in cloud sessions. Start a session on this machine and run it there."));
    if let Some(text) = doctor.or(teleport) {
        return Some(SlashRefusal::Notice(text));
    }
    let text = match unavailable_why(typed) {
        Some(why) => format!("/{typed} isn't available in cloud sessions \u{b7} {why}"),
        None => format!("/{typed} isn't available in cloud sessions yet"),
    };
    Some(SlashRefusal::Feedback { key: format!("remote-slash-command-unavailable-{typed}"), text })
}

fn reported_fast_mode(payload: &Value) -> Option<bool> {
    let reports = match payload.get("type").and_then(Value::as_str) {
        Some("system") => payload.get("subtype").and_then(Value::as_str) == Some("init"),
        Some("result") => true,
        _ => false,
    };
    if !reports {
        return None;
    }
    match payload.get("fast_mode_state").and_then(Value::as_str) {
        Some("on" | "cooldown") => Some(true),
        Some("off") if payload.get("fast_mode_disabled_reason").and_then(Value::as_str) != Some("model_not_allowed") => Some(false),
        _ => None,
    }
}

impl App {
    pub(super) fn remote_attached(&self) -> bool {
        self.remote.is_some()
    }

    pub(super) fn remote_created(&self) -> bool {
        self.remote.as_ref().is_some_and(|viewer| viewer.created)
    }

    pub(super) fn remote_open_turn(&mut self) {
        if !self.remote_created() {
            return;
        }
        self.begin_turn();
        self.repin();
        self.streaming = true;
        self.auto_scroll = true;
    }

    pub(super) fn remote_submit(&mut self, raw: String) {
        let Some(viewer) = self.remote.as_mut() else { return };
        viewer.send_prompt(&raw);
        self.remember_input(&raw);
        self.items.push(UiItem::User(super::Prompt::sent_now(raw)));
        self.begin_turn();
        self.repin();
        self.streaming = true;
        self.auto_scroll = true;
    }

    pub(super) fn remote_interrupt(&mut self) {
        if let Some(viewer) = &self.remote {
            viewer.interrupt();
        }
        self.end_remote_turn();
    }

    pub(super) fn remote_pulse(&mut self) {
        if let Some(viewer) = self.remote.as_mut() {
            viewer.pulse();
        }
    }

    fn end_remote_turn(&mut self) {
        self.streaming = false;
        self.turn_started = None;
        if let Some(held) = self.tip_held.take() {
            if let Some(tip) = &held {
                crate::tips::record_shown(tip);
            }
            self.spinner_tip = held;
        }
    }

    pub(super) fn service_remote(&mut self) {
        let Some(viewer) = self.remote.as_mut() else { return };
        let updates = viewer.take_updates();
        for update in updates {
            super::frame_clock::changed();
            match update {
                Update::Link(_) => {}
                Update::Refused(warning) => {
                    self.items.push(UiItem::CloudNotice(warning));
                    self.auto_scroll = true;
                }
                Update::Event(payload) => {
                    if let Some(on) = reported_fast_mode(&payload) {
                        crate::fast_mode::set_session(on);
                    }
                    self.remote_event(payload)
                }
            }
        }
        self.settle_remote_mode_push();
    }

    pub(super) fn remote_push_mode(&mut self, fallback: Mode) {
        let mode = self.mode;
        let Some(viewer) = self.remote.as_mut() else { return };
        let request = viewer.control(serde_json::json!({"subtype": "set_permission_mode", "mode": mode.as_str()}));
        let (sender, outcome) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let _ = sender.send(request.await);
        });
        // A later press supersedes an earlier one still in flight.
        self.remote_mode_push = Some(ModePush { mode, fallback, outcome });
    }

    fn settle_remote_mode_push(&mut self) {
        let Some(push) = self.remote_mode_push.as_mut() else { return };
        let outcome = match push.outcome.try_recv() {
            Ok(outcome) => outcome,
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => return,
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                self.remote_mode_push = None;
                return;
            }
        };
        let Some(push) = self.remote_mode_push.take() else { return };
        let link_up = self.remote.as_ref().is_some_and(|viewer| viewer.link == Link::Connected);
        let Some((key, text)) = mode_push_notice(push.mode, &outcome, link_up) else { return };
        if let Control::Refused(reason) | Control::TimedOut(reason) = &outcome {
            crate::skills::debug_log_line(&format!("[remote] set_permission_mode rejected: {reason}"));
        }
        if self.mode == push.mode {
            self.mode = push.fallback;
            let mut policy = self.rt.policy.lock().unwrap_or_else(|error| error.into_inner());
            policy.mode = push.fallback;
            policy.settle_auto_strip();
        }
        let note = super::notifications::Notification::text(key, text, Some(super::notifications::Tone::Warning), super::notifications::Priority::Immediate);
        self.notifications.add(note, Instant::now());
        super::frame_clock::changed();
    }

    fn remote_event(&mut self, payload: Value) {
        match payload.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                let Some(blocks) = payload.pointer("/message/content").and_then(Value::as_array) else { return };
                let mut thinking = String::new();
                for block in blocks {
                    match block.get("type").and_then(Value::as_str) {
                        Some("thinking") => {
                            thinking.push_str(block.get("thinking").and_then(Value::as_str).unwrap_or(""));
                        }
                        Some("text") => {
                            let text = block.get("text").and_then(Value::as_str).unwrap_or("");
                            if text.is_empty() {
                                continue;
                            }
                            self.items.push(UiItem::Assistant {
                                text: text.to_string(),
                                thinking: std::mem::take(&mut thinking),
                                streaming: false,
                                restored: false,
                                header: assistant_header(&self.model, &crate::tui::timefmt::Clock::current(), false),
                            });
                        }
                        Some("tool_use") => {
                            self.items.push(UiItem::Tool {
                                id: block.get("id").and_then(Value::as_str).unwrap_or("").to_string(),
                                name: block.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
                                input: block.get("input").cloned().unwrap_or(Value::Null),
                                result: None,
                                result_json: None,
                                is_error: false,
                                rejected: false,
                                summary: None,
                                subagent: String::new(),
                                done: false,
                                expanded: self.expand,
                                blink_at: Instant::now(),
                                running_at: Some(Instant::now()),
                                post_hooks: 0,
                                ran: None,
                                denial: None,
                            });
                        }
                        _ => {}
                    }
                }
            }
            Some("user") => {
                let content = payload.pointer("/message/content");
                let results: Vec<&Value> = content
                    .and_then(Value::as_array)
                    .map(|blocks| {
                        blocks
                            .iter()
                            .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"))
                            .collect()
                    })
                    .unwrap_or_default();
                if results.is_empty() {
                    self.items.extend(history_items(std::slice::from_ref(&payload), &self.model));
                } else {
                    let structured = payload.get("tool_use_result").cloned();
                    for block in results {
                        let id = block.get("tool_use_id").and_then(Value::as_str).unwrap_or("");
                        let text = match block.get("content") {
                            Some(Value::String(text)) => text.clone(),
                            Some(Value::Array(parts)) => parts
                                .iter()
                                .filter_map(|part| part.get("text").and_then(Value::as_str))
                                .collect::<Vec<_>>()
                                .join("\n"),
                            Some(other) => other.to_string(),
                            None => String::new(),
                        };
                        let error = block.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                        if let Some(UiItem::Tool { result, result_json, is_error, done, .. }) = self
                            .items
                            .iter_mut()
                            .rev()
                            .find(|item| matches!(item, UiItem::Tool { id: tool, .. } if tool == id))
                        {
                            *result = Some(text);
                            *result_json = structured.clone();
                            *is_error = error;
                            *done = true;
                        }
                    }
                }
            }
            Some("result") => self.end_remote_turn(),
            _ => return,
        }
        self.auto_scroll = true;
    }

    pub(super) fn remote_slash_refusal(&self, raw: &str) -> Option<SlashRefusal> {
        let viewer = self.remote.as_ref()?;
        let settings = crate::config::skills_settings(&self.cwd);
        let switched_off = ["doctor", "checkup"]
            .iter()
            .any(|name| settings.get("skillOverrides").and_then(|overrides| overrides.get(name)).and_then(Value::as_str) == Some("off"));
        slash_refusal(raw, &viewer.id, !crate::commands::doctor_command_enabled() || switched_off)
    }

    pub(super) fn show_remote_refusal(&mut self, refusal: SlashRefusal) {
        match refusal {
            SlashRefusal::Notice(text) => {
                self.items.push(UiItem::SystemNotice(text));
                self.auto_scroll = true;
                self.repin();
            }
            SlashRefusal::Feedback { key, text } => {
                let note = super::notifications::Notification::text(key, text, None, super::notifications::Priority::Medium);
                self.notifications.add(note, Instant::now());
            }
        }
    }

    pub(super) fn remote_status_line(&self, width: usize) -> Option<Line<'static>> {
        let viewer = self.remote.as_ref()?;
        let (suffix, color) = match viewer.link {
            Link::Connecting | Link::Connected => ("", self.ide_accent()),
            Link::Reconnecting => (" \u{b7} reconnecting\u{2026}", self.theme.warning),
            Link::Disconnected => (" \u{b7} disconnected", self.theme.error),
        };
        let text = format!("\u{25ce} cloud{suffix}");
        let pad = width.saturating_sub(text.chars().count() + 2);
        let link = crate::ansi::link_style(crate::ansi::SESSION_LINK_ID).fg(color);
        Some(Line::from(vec![Span::raw(" ".repeat(pad)), Span::styled(text, link)]))
    }
}

pub(super) async fn detach(viewer: Viewer) {
    let created = viewer.created.then(|| viewer.id.clone());
    viewer.detach().await;
    if let Some(id) = created {
        let program = super::resume_hint::invoked_program();
        let text = ["", "Resume this session with:", &format!("{program} --cloud {id}"), ""]
            .iter()
            .map(|row| format!("\x1b[2m{row}\x1b[22m"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut out = std::io::stdout();
        let _ = std::io::Write::write_all(&mut out, text.as_bytes());
        let _ = std::io::Write::flush(&mut out);
        return;
    }
    if let Ok(args) = crate::agentview::parse_args(&[]) {
        crate::fleetview::run(&args);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn screen(app: &mut App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(200, 30)).expect("a test terminal");
        terminal.draw(|frame| app.draw(frame)).expect("a frame");
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| (0..buffer.area.width).map(|x| buffer[(x, y)].symbol()).collect::<String>().trim_end().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn feedback(name: &str, text: &str) -> Option<SlashRefusal> {
        Some(SlashRefusal::Feedback { key: format!("remote-slash-command-unavailable-{name}"), text: text.to_string() })
    }

    #[tokio::test]
    async fn a_command_the_cloud_session_does_not_take_is_answered_on_the_attached_screen() {
        let cwd = crate::platform::canonicalize(std::env::temp_dir()).unwrap().join(format!("remote-view-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let (mut app, _events) = App::for_test(&cwd);
        assert_eq!(app.remote_slash_refusal("/teleport"), None, "only an attached screen refuses");
        app.remote = Some(Viewer::for_test("cse_01AbC"));

        let teleport = app.remote_slash_refusal("  /tp now").unwrap();
        assert_eq!(
            teleport,
            SlashRefusal::Notice("/tp isn't available in cloud sessions. To continue on your computer, run this in a shell: mikmik --teleport session_01AbC".into())
        );
        app.show_remote_refusal(teleport);
        let text = screen(&mut app);
        assert!(
            text.contains("\u{2237} /tp isn't available in cloud sessions. To continue on your computer, run this in a shell: mikmik --teleport session_01AbC"),
            "{text}"
        );

        let ide = app.remote_slash_refusal("/ide").unwrap();
        let why = "/ide isn't available in cloud sessions \u{b7} the session runs in a cloud container that can't reach your IDE";
        assert_eq!(Some(&ide), feedback("ide", why).as_ref());
        app.show_remote_refusal(ide);
        assert_eq!(app.notifications.text_of("remote-slash-command-unavailable-ide").as_deref(), Some(why));
        let text = screen(&mut app);
        assert!(text.contains(why), "{text}");
        assert_eq!(
            app.remote_slash_refusal("/continue"),
            feedback("continue", &format!("/continue isn't available in cloud sessions \u{b7} {OPEN_ANOTHER}"))
        );

        assert_eq!(app.remote_slash_refusal("/model"), None);
        assert_eq!(app.remote_slash_refusal("/no-such-command"), None);
        std::mem::forget(app);
        let _ = std::fs::remove_dir_all(&cwd);

        assert_eq!(
            slash_refusal("/checkup", "session_1", false),
            Some(SlashRefusal::Notice("/checkup isn't available in cloud sessions. Start a session on this machine and run it there.".into()))
        );
        assert_eq!(slash_refusal("/doctor", "session_1", true), feedback("doctor", "/doctor isn't available in cloud sessions yet"));
        assert_eq!(slash_refusal("/teleport", "local-1", false), feedback("teleport", "/teleport isn't available in cloud sessions yet"));
    }

    #[test]
    fn a_mode_switch_the_cloud_session_did_not_take_is_named_by_why() {
        use serde_json::json;
        assert_eq!(mode_push_notice(Mode::AcceptEdits, &Control::Answered(json!({})), false), None);
        assert_eq!(
            mode_push_notice(Mode::AcceptEdits, &Control::Refused(NOT_DELIVERED.into()), true),
            Some(("remote-permission-mode-rejected", "Couldn't reach the cloud session to switch to acceptEdits mode".to_string()))
        );
        let unsynced = Some((
            "remote-permission-mode-unsynced",
            "Couldn't reach the cloud session \u{2014} permission mode may be out of sync \u{b7} shift+tab to retry".to_string(),
        ));
        assert_eq!(mode_push_notice(Mode::Plan, &Control::Refused("[RemoteSessionManager] Cannot send: not connected".into()), false), unsynced);
        assert_eq!(
            mode_push_notice(Mode::Plan, &Control::Refused("[RemoteSessionManager] Cannot send: not connected".into()), true),
            Some(("remote-permission-mode-rejected", "Remote session couldn't switch to Plan mode".to_string()))
        );
        assert_eq!(
            mode_push_notice(Mode::BypassPermissions, &Control::Refused("not allowed here".into()), true),
            Some(("remote-permission-mode-rejected", "Remote session couldn't switch to Bypass Permissions mode".to_string()))
        );
        assert_eq!(
            mode_push_notice(Mode::Manual, &Control::TimedOut("no answer".into()), false),
            Some(("remote-permission-mode-rejected", "Remote session couldn't switch to Manual mode".to_string()))
        );
    }

    #[tokio::test]
    async fn a_chip_press_the_unreachable_session_misses_goes_back_with_a_note() {
        let cwd = crate::platform::canonicalize(std::env::temp_dir()).unwrap().join(format!("remote-mode-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let (mut app, _events) = App::for_test(&cwd);
        app.remote = Some(Viewer::for_test("cse_01AbC"));
        app.mode = Mode::AcceptEdits;
        app.remote_push_mode(Mode::Manual);
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            app.service_remote();
            if app.remote_mode_push.is_none() {
                break;
            }
        }
        assert_eq!(app.mode, Mode::Manual);
        assert_eq!(
            app.notifications.text_of("remote-permission-mode-unsynced").as_deref(),
            Some("Couldn't reach the cloud session \u{2014} permission mode may be out of sync \u{b7} shift+tab to retry")
        );
        std::mem::forget(app);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn the_worker_reports_its_fast_mode_on_init_and_results() {
        use serde_json::json;
        assert_eq!(reported_fast_mode(&json!({"type": "system", "subtype": "init", "fast_mode_state": "cooldown"})), Some(true));
        assert_eq!(reported_fast_mode(&json!({"type": "result", "fast_mode_state": "off"})), Some(false));
        assert_eq!(reported_fast_mode(&json!({"type": "result", "fast_mode_state": "off", "fast_mode_disabled_reason": "model_not_allowed"})), None);
        assert_eq!(reported_fast_mode(&json!({"type": "system", "subtype": "status", "fast_mode_state": "on"})), None);
        assert_eq!(reported_fast_mode(&json!({"type": "result", "fast_mode_state": "sometimes"})), None);
    }
}
