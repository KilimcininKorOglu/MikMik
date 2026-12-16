use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;

use super::super::markdown::Theme;
use super::super::notifications::{Notification, Priority, Tone};
use super::super::App;
use super::dialogs::{indented, option_rows, wrap_spans};
use crate::classifier_rules::{auto_default_options, AUTO_DEFAULT_BODY, AUTO_DEFAULT_TITLE};
use crate::permissions::Mode;

const SEEN: &str = "hasSeenAutoDefaultNudge";
const GATE: &str = "tengu_maple_pier";
const UNAVAILABLE: &str = "auto mode is unavailable right now";

static DECIDED: AtomicBool = AtomicBool::new(false);
static SHOWN: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Debug)]
pub(in super::super) struct Nudge {
    pub(super) current: String,
    pub(super) sel: usize,
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Number(number)) => number.as_f64().is_some_and(|number| number != 0.0),
        Some(_) => true,
    }
}

fn due(global: &Value, sources: &[(String, Value)], auto_open: bool) -> Option<String> {
    if !truthy(global.get("hasCompletedOnboarding")) || truthy(global.get(SEEN)) || !crate::flags::on(GATE) {
        return None;
    }
    let default_mode = |name: &str| {
        sources.iter().find(|(source, _)| source == name).and_then(|(_, value)| value.pointer("/permissions/defaultMode")).cloned()
    };
    let user = default_mode("userSettings");
    let elsewhere = ["projectSettings", "localSettings", "flagSettings", "policySettings"]
        .iter()
        .any(|name| truthy(default_mode(name).as_ref()));
    let user = user.filter(|mode| truthy(Some(mode)))?;
    let user = user.as_str()?;
    (user != "auto" && !elsewhere && auto_open).then(|| user.to_string())
}

pub(super) fn opening(app: &App) -> Option<Nudge> {
    if DECIDED.swap(true, Ordering::SeqCst) || super::super::background::background_session() {
        return None;
    }
    let auto_open = super::super::auto_gate::closed_reason(&app.model).is_none();
    due(&crate::config::read_global_root(), &crate::config::settings_sources(), auto_open)
        .map(|current| Nudge { current, sel: 0 })
}

fn indicator(mode: &str) -> String {
    Mode::parse(mode).map_or_else(|| mode.to_string(), |mode| mode.indicator().to_string())
}

pub(super) fn impression(nudge: &Nudge) {
    if !SHOWN.swap(true, Ordering::SeqCst) {
        crate::skills::debug_log_line(&format!("tengu_auto_default_nudge_shown current_mode={}", nudge.current));
    }
}

pub(super) fn labels(nudge: &Nudge) -> [String; 2] {
    let [(accept, _), (decline, _)] = auto_default_options(&indicator(&nudge.current));
    [accept, decline]
}

pub(super) fn lines(nudge: &Nudge, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let accent = Style::default().fg(theme.suggestion);
    let room = width.saturating_sub(6).max(1);
    let mut out = vec![
        Line::from(Span::styled("\u{2500}".repeat(width.max(1)), accent)),
        Line::from(vec![Span::raw(" "), Span::styled(AUTO_DEFAULT_TITLE, accent.add_modifier(Modifier::BOLD))]),
        Line::default(),
    ];
    out.extend(indented("   ", wrap_spans(&[(AUTO_DEFAULT_BODY.to_string(), Style::default())], room)));
    out.push(Line::default());
    let labels = labels(nudge);
    out.extend(option_rows(&[labels[0].as_str(), labels[1].as_str()], nudge.sel, false, "   ", true, theme));
    out.push(Line::default());
    out
}

impl App {
    pub(super) fn auto_default_nudge_answered(&mut self, nudge: &Nudge, result: &str) {
        let outcome = match result {
            "accept" => self.auto_default_accept(),
            "decline" => "declined",
            _ => return,
        };
        if outcome != "gate_off" {
            let _ = crate::config::transact_global(|root| {
                if !truthy(root.get(SEEN)) {
                    root[SEEN] = Value::Bool(true);
                }
                Ok(())
            });
        }
        crate::skills::debug_log_line(&format!(
            "tengu_auto_default_nudge_resolved choice={result} outcome={outcome} current_mode={}",
            nudge.current
        ));
    }

    fn auto_default_accept(&mut self) -> &'static str {
        if let Some(reason) = super::super::auto_gate::entry_refusal(&self.model) {
            let text = if reason.is_empty() { UNAVAILABLE } else { reason };
            let note = Notification::text("auto-default-nudge-unavailable", text, Some(Tone::Warning), Priority::High);
            self.notifications.add(note, Instant::now());
            return "gate_off";
        }
        crate::turn_reminders::note_mode(self.mode, Mode::Auto);
        self.mode = Mode::Auto;
        {
            let mut policy = self.rt.policy.lock().unwrap_or_else(|error| error.into_inner());
            policy.mode = Mode::Auto;
            policy.settle_auto_strip();
        }
        if let Some(session) = self.rt.session.lock().unwrap_or_else(|error| error.into_inner()).as_mut() {
            session.set_permission_mode(Mode::Auto.as_str());
        }
        if let Err(error) = crate::config::transact_user_settings(|object| {
            crate::config::set_path_in(object, &["permissions", "defaultMode"], Some(Value::String("auto".into())));
            Ok(())
        }) {
            crate::skills::debug_log_line(&format!("auto default nudge: could not save permissions.defaultMode: {error}"));
        }
        "switched"
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::due;

    fn sources(user: serde_json::Value, project: serde_json::Value) -> Vec<(String, serde_json::Value)> {
        vec![("userSettings".into(), user), ("projectSettings".into(), project)]
    }

    #[test]
    fn offered_only_for_a_user_default_other_than_auto_that_nothing_overrides() {
        let onboarded = json!({"hasCompletedOnboarding": true});
        let user = |mode: &str| json!({"permissions": {"defaultMode": mode}});
        assert_eq!(due(&onboarded, &sources(user("acceptEdits"), json!({})), true).as_deref(), Some("acceptEdits"));
        assert_eq!(due(&onboarded, &sources(user("auto"), json!({})), true), None);
        assert_eq!(due(&onboarded, &sources(json!({}), json!({})), true), None);
        assert_eq!(due(&onboarded, &sources(user("default"), user("plan")), true), None);
        assert_eq!(due(&onboarded, &sources(user("default"), json!({})), false), None);
        assert_eq!(due(&json!({}), &sources(user("default"), json!({})), true), None);
        assert_eq!(
            due(&json!({"hasCompletedOnboarding": true, "hasSeenAutoDefaultNudge": true}), &sources(user("default"), json!({})), true),
            None
        );
    }
}
