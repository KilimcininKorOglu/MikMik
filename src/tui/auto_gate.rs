use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use serde_json::Value;

use crate::permissions::Mode;
use crate::tools::Runtime;
use super::{App, UiItem, permission_dialog};
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::classifier::server::{gateway_warning, PASSTHROUGH};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum GatewayChoice {
    Pending,
    Stay,
    Left,
}

impl App {
    pub(super) fn unchecked_gateway(&self) -> Option<String> {
        if self.gateway_choice != GatewayChoice::Pending || self.mode != Mode::Auto
            || self.permission.as_ref()?.dialog.asked_reason.as_deref() != Some(crate::classifier::server::NO_CHECK_FOR_SESSION_ASK)
            || self.rt.api.no_allowed_classifier_model()
        {
            return None;
        }
        crate::api::classifier_host(self.rt.api.base_url())
    }

    pub(super) fn gateway_choice_key(&mut self, key: KeyEvent, host: &str) {
        match key.code {
            KeyCode::Enter => {
                self.gateway_choice = GatewayChoice::Stay;
                let text = gateway_warning(host, true);
                if let Some(session) = self.rt.session.lock().unwrap().as_mut() {
                    if let Err(error) = session.record_informational(&text, "warning") {
                        crate::skills::debug_log_line(&format!("could not record auto mode warning: {error}"));
                    }
                }
                self.items.push(UiItem::Warning(text));
                self.repin();
            }
            KeyCode::BackTab | KeyCode::Esc => {
                let leave = key.code == KeyCode::BackTab;
                self.settle_permission(permission_dialog::KeyOutcome::Decided {
                    response: super::PermissionResponse::Deny { feedback: None },
                    mode: None,
                    stops: true,
                    feedback: None,
                });
                if leave {
                    self.gateway_choice = GatewayChoice::Left;
                    self.switch_permission_mode(Mode::AcceptEdits);
                }
            }
            _ => {}
        }
    }

    pub(super) fn gateway_choice_lines(&self, host: &str, width: u16) -> Vec<Line<'static>> {
        let accent = Style::default().fg(self.theme.suggestion);
        let mut lines = vec![Line::from(Span::styled("─".repeat(width as usize), accent))];
        let cap = width.saturating_sub(4).max(1) as usize;
        let mut paragraph = |text: &str, style| {
            if lines.len() > 1 {
                lines.push(Line::default());
            }
            for row in super::wrap_words(text, cap) {
                lines.push(Line::from(Span::styled(format!("  {row}"), style)));
            }
        };
        paragraph("Auto mode can't check actions in this session", accent.add_modifier(Modifier::BOLD));
        paragraph(&format!("Auto mode's safety check runs on the server. Your requests go through {host}, and the check isn't getting through."), Style::default());
        paragraph("You can stay in auto mode and approve each action that needs the check yourself.", Style::default());
        paragraph("Or you can leave for accept edits mode, which has no safety check, and auto mode stays off. These then run without asking: file edits and commands such as rm and cp in your working folders, some tools, such as subagents and scheduled tasks, and anything allowed by rules that auto mode set aside, such as Bash(*). This turn stops, so its waiting actions don't run, but background tasks go on. MikMik goes on at your next message, or sooner.", Style::default());
        paragraph(&format!("To fix this, use a Claude model and have the gateway allow the check: {PASSTHROUGH}"), Style::default());
        paragraph("enter to stay in auto mode · shift+tab to leave for accept edits mode and stop · esc to cancel", self.theme.dim_style());
        lines
    }
}

const UNCHECKED: u8 = 0;
const AVAILABLE: u8 = 1;
const UNAVAILABLE: u8 = 2;

static STATE: AtomicU8 = AtomicU8::new(UNCHECKED);
/// Whether the last poll saw the session in auto mode: `UNCHECKED` before
/// the first poll, then `AVAILABLE` (in auto) or `UNAVAILABLE` (not).
static SEEN_IN_AUTO: AtomicU8 = AtomicU8::new(UNCHECKED);
static REARMED: AtomicBool = AtomicBool::new(false);
static FLAG_CLI: AtomicBool = AtomicBool::new(false);

pub(crate) fn set_flag_cli() {
    FLAG_CLI.store(true, Ordering::SeqCst);
}

pub(super) async fn refresh_after_login(session_id: String) {
    crate::config::refresh_growthbook_after_login(&session_id).await;
    REARMED.store(true, Ordering::SeqCst);
}

pub(crate) fn closed_reason(model: &str) -> Option<&'static str> {
    let by_settings = crate::config::with_settings_sources(|sources| sources.iter().any(|(_, source)| crate::classifier_rules::disables_auto_mode(source)));
    let circuit_broken = crate::config::growthbook_feature("tengu_auto_mode_config")
        .and_then(|config| config.get("enabled").and_then(Value::as_str).map(str::to_string))
        .as_deref()
        == Some("disabled");
    if by_settings {
        Some("auto mode disabled by settings")
    } else if circuit_broken {
        Some("auto mode is unavailable for your plan")
    } else if !crate::model::supports_auto_mode(model) {
        Some("auto mode unavailable for this model")
    } else {
        None
    }
}

// A write may still be settling in the watcher. Check the composed policy
// before committing the mode, not just when the next poll observes it.
fn managed_entry_disabled() -> bool {
    let current = crate::managed_settings::resolve().map(Value::Object);
    crate::config::with_settings_sources(|sources| managed_disabled(sources, current.as_ref()))
}

fn managed_disabled(sources: &[(String, Value)], current: Option<&Value>) -> bool {
    current.is_some_and(crate::classifier_rules::disables_auto_mode)
        || sources.iter().any(|(name, source)| name == "policySettings" && crate::classifier_rules::disables_auto_mode(source))
}

pub(crate) fn managed_entry_refusal() -> Option<&'static str> {
    managed_entry_disabled().then_some("auto mode disabled by settings")
}

pub(crate) fn entry_refusal(model: &str) -> Option<&'static str> {
    managed_entry_refusal().or_else(|| closed_reason(model))
}

pub(crate) fn approval_mode(mode: Mode) -> Mode {
    if mode == Mode::Auto && managed_entry_disabled() {
        super::note_auto_mode_left_by_settings();
        Mode::Manual
    } else {
        mode
    }
}

pub(super) fn cycle(mode: Mode, bypass: bool, gateway: GatewayChoice) -> Mode {
    let available = gateway != GatewayChoice::Left && STATE.load(Ordering::SeqCst) == AVAILABLE;
    cycle_with_policy(mode, bypass, available, managed_entry_disabled)
}

fn cycle_with_policy(mode: Mode, bypass: bool, available: bool, disabled: impl FnOnce() -> bool) -> Mode {
    let next = mode.cycle(bypass, available);
    if next == Mode::Auto && disabled() { mode.cycle(bypass, false) } else { next }
}

/// Entering auto mode in a running session, by any route (the mode cycle,
/// leaving plan mode, a host's or remote control's mode change), has the
/// organization's settings fetched again. A launch in auto mode is not an
/// entry: the launch has just fetched them.
fn note_auto_entry(rt: &Runtime) {
    let in_auto = rt.policy.lock().unwrap_or_else(|error| error.into_inner()).mode == Mode::Auto;
    let before = SEEN_IN_AUTO.swap(if in_auto { AVAILABLE } else { UNAVAILABLE }, Ordering::SeqCst);
    if in_auto && before == UNAVAILABLE {
        REARMED.store(true, Ordering::SeqCst);
        crate::managed_settings::recheck_on_auto_mode_entry();
    }
}

impl App {
    pub(super) fn poll_auto_gate(&mut self, model_changed: bool) {
        note_auto_entry(&self.rt);
        let launch = STATE.load(Ordering::SeqCst) == UNCHECKED;
        if !REARMED.swap(false, Ordering::SeqCst) && !launch && !model_changed {
            return;
        }
        if let Some(notice) = check(&self.rt, launch) {
            self.mode = self.rt.policy.lock().unwrap_or_else(|error| error.into_inner()).mode;
            if let Some(session) = self.rt.session.lock().unwrap_or_else(|error| error.into_inner()).as_mut() {
                session.set_permission_mode(self.mode.as_str());
            }
            self.notify_auto_gate(notice);
        }
    }
}

fn check(rt: &Runtime, launch: bool) -> Option<&'static str> {
    let model = rt.model.lock().unwrap_or_else(|error| error.into_inner()).clone();
    let reason = closed_reason(&model);
    let was_available = STATE.swap(if reason.is_some() { UNAVAILABLE } else { AVAILABLE }, Ordering::SeqCst) == AVAILABLE;
    let reason = reason?;
    let mut policy = rt.policy.lock().unwrap_or_else(|error| error.into_inner());
    let in_auto = policy.mode == Mode::Auto || (policy.mode == Mode::Plan && policy.plan_return == Some(Mode::Auto));
    if policy.mode == Mode::Auto {
        policy.mode = if policy.interactive { Mode::Manual } else { Mode::Default };
        policy.settle_auto_strip();
    } else if in_auto {
        policy.plan_return = Some(if policy.interactive { Mode::Manual } else { Mode::Default });
    }
    // A launch that fell back from auto mode for its model already says so.
    if in_auto && launch && reason == "auto mode unavailable for this model" {
        return None;
    }
    (in_auto || (FLAG_CLI.load(Ordering::SeqCst) && was_available)).then_some(reason)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_live_managed_disable_overrides_the_cached_mode_cycle() {
        let mut sources = vec![("policySettings".into(), json!({}))];
        for policy in [json!({"disableAutoMode": "disable"}), json!({"permissions": {"disableAutoMode": "disable"}})] {
            for (mode, bypass) in [(Mode::Plan, false), (Mode::BypassPermissions, true)] {
                let cycle = |current| cycle_with_policy(mode, bypass, true, || managed_disabled(&sources, current));
                assert_eq!(cycle(None), Mode::Auto);
                assert_eq!(cycle(Some(&policy)), Mode::Manual);
            }
            sources[0].1 = policy;
            assert_eq!(cycle_with_policy(Mode::Plan, false, true, || managed_disabled(&sources, None)), Mode::Manual);
            sources[0].1 = json!({});
        }
        assert_eq!(cycle_with_policy(Mode::Plan, false, false, || unreachable!()), Mode::Manual);
        assert_eq!(cycle_with_policy(Mode::Plan, true, true, || unreachable!()), Mode::BypassPermissions);
    }
}
