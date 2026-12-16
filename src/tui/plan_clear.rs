use std::sync::Mutex;

use serde_json::Value;

use super::permission_dialog::{Choice, DialogState, Effect, Seg};
use super::App;
use crate::agent::PermissionUpdate;
use crate::api::Usage;
use crate::permissions::Mode;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Pending {
    pub mode: Mode,
    pub plan: String,
    pub feedback: Option<String>,
}

static PENDING: Mutex<Option<Pending>> = Mutex::new(None);

pub(super) fn picked(pending: Pending) {
    *PENDING.lock().unwrap_or_else(|error| error.into_inner()) = Some(pending);
}

fn shown() -> bool {
    crate::config::merged_setting("showClearContextOnPlanAccept").and_then(|value| value.as_bool()) == Some(true)
}

fn used_percent(usage: Option<&Usage>, model: &str) -> Option<u64> {
    let usage = usage?;
    let size = crate::config::context_window(model).max(1);
    let input = usage.input_tokens + usage.cache_creation_input_tokens + usage.cache_read_input_tokens;
    Some(((input as f64 / size as f64 * 100.0) + 0.5).floor().clamp(0.0, 100.0) as u64)
}

pub(super) fn offer(state: &mut DialogState, input: &Value, usage: Option<&Usage>, model: &str) {
    let empty = input.get("plan").and_then(Value::as_str).unwrap_or("").trim().is_empty();
    if shown() && !empty {
        add_row(state, input, used_percent(usage, model));
    }
}

fn add_row(state: &mut DialogState, input: &Value, used: Option<u64>) {
    let first = state.dialog.choices.first().and_then(|choice| match &choice.effect {
        Effect::Grant(updates) => updates.iter().find_map(|update| match update {
            PermissionUpdate::SetMode(mode) => Some(*mode),
            _ => None,
        }),
        _ => None,
    });
    let (mode, tail) = match first {
        Some(Mode::BypassPermissions) => (Mode::BypassPermissions, "bypass permissions"),
        Some(Mode::Auto) => (Mode::Auto, "use auto mode"),
        _ => (Mode::AcceptEdits, "auto-accept edits"),
    };
    let used = used.map(|used| format!(" ({used}% used)")).unwrap_or_default();
    let plan = input.get("plan").and_then(Value::as_str).unwrap_or("").to_string();
    state.dialog.choices.insert(
        0,
        Choice {
            label: vec![Seg { text: format!("Yes, clear context{used} and {tail}"), bold: false, dim: false }],
            note: None,
            effect: Effect::ClearContext { mode, plan },
            amend: Some(super::permission_dialog::Amend::Accept),
        },
    );
    state.dialog.cycle_choice = Some(0);
}

fn message(plan: &str, transcript: &str, teams: bool, feedback: Option<&str>) -> String {
    let mut text = format!(
        "Implement the following plan:\n\n{plan}\n\nIf you need specific details from before exiting plan mode (like exact code snippets, error messages, or content you generated), read the full transcript at: {transcript}"
    );
    if teams {
        text.push_str("\n\nIf this plan can be broken down into multiple independent tasks, consider spawning named teammates with the Agent tool (pass a `name`) to parallelize the work.");
    }
    if let Some(feedback) = feedback {
        text.push_str(&format!("\n\nUser feedback on this plan: {feedback}"));
    }
    text
}

pub(super) async fn service(app: &mut App) {
    if app.streaming || app.agent.is_some() || app.dialog_active() {
        return;
    }
    let Some(pending) = PENDING.lock().unwrap_or_else(|error| error.into_inner()).take() else { return };
    let transcript = app
        .rt
        .session
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().map(|session| session.path.clone()))
        .unwrap_or_else(|| crate::config::project_dir(&app.cwd).join(format!("{}.jsonl", app.session_id)));
    let text = message(&pending.plan, &transcript.display().to_string(), crate::teams::enabled(), pending.feedback.as_deref());
    if app.clear_now().await.is_err() {
        return;
    }
    let mode = super::auto_gate::approval_mode(pending.mode);
    crate::turn_reminders::note_mode(app.mode, mode);
    app.mode = mode;
    {
        let mut policy = app.rt.policy.lock().unwrap_or_else(|error| error.into_inner());
        policy.mode = app.mode;
        policy.settle_auto_strip();
    }
    if let Some(session) = app.rt.session.lock().unwrap_or_else(|error| error.into_inner()).as_mut() {
        session.set_permission_mode(app.mode.as_str());
    }
    app.submit_prompt(text);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::permission_dialog::KeyOutcome;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn card(first: Mode) -> DialogState {
        let grant = |mode| Effect::Grant(vec![PermissionUpdate::SetMode(mode)]);
        let choice = |text: &str, effect| Choice { label: vec![Seg { text: text.into(), bold: false, dim: false }], note: None, effect, amend: None };
        DialogState::new(
            super::super::permission_dialog::Dialog {
                title: "Ready to code?".into(),
                framed_margins: false,
                subtitle: None,
                body: super::super::permission_dialog::Body::Text { text: String::new(), gutter: true },
                reason: None,
                warning: None,
                question: Vec::new(),
                choices: vec![choice("Yes, and use auto mode", grant(first)), choice("Yes, manually approve edits", grant(Mode::Default))],
                footer: true,
                cycle_choice: Some(0),
            },
            Default::default(),
        )
    }

    #[test]
    fn the_clear_row_leads_with_the_cards_mode_and_the_share_used() {
        let input = serde_json::json!({"plan": "1. do it"});
        let mut state = card(Mode::Auto);
        add_row(&mut state, &input, Some(42));
        let label: String = state.dialog.choices[0].label.iter().map(|seg| seg.text.as_str()).collect();
        assert_eq!(label, "Yes, clear context (42% used) and use auto mode");
        assert_eq!(state.dialog.choices.len(), 3);
        let mut state = card(Mode::BypassPermissions);
        add_row(&mut state, &input, None);
        let label: String = state.dialog.choices[0].label.iter().map(|seg| seg.text.as_str()).collect();
        assert_eq!(label, "Yes, clear context and bypass permissions");
        let mut state = card(Mode::AcceptEdits);
        add_row(&mut state, &input, Some(7));
        let outcome = state.key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert!(matches!(outcome, KeyOutcome::Decided { response: crate::agent::PermissionResponse::Deny { feedback: None }, stops: true, .. }), "{outcome:?}");
        let pending = PENDING.lock().unwrap().take();
        assert_eq!(pending, Some(Pending { mode: Mode::AcceptEdits, plan: "1. do it".into(), feedback: None }));
    }

    #[test]
    fn the_first_prompt_carries_the_plan_the_transcript_and_the_feedback() {
        assert_eq!(
            message("Step one", "/t/s.jsonl", false, Some("be brief")),
            "Implement the following plan:\n\nStep one\n\nIf you need specific details from before exiting plan mode (like exact code snippets, error messages, or content you generated), read the full transcript at: /t/s.jsonl\n\nUser feedback on this plan: be brief"
        );
        assert_eq!(used_percent(None, "claude-sonnet-4-5"), None, "no call yet: no share");
        assert_eq!(used_percent(Some(&Usage { input_tokens: u64::MAX / 4, ..Usage::default() }), "claude-sonnet-4-5"), Some(100), "held at 100");
        assert!(message("p", "t", true, None).ends_with("consider spawning named teammates with the Agent tool (pass a `name`) to parallelize the work."));
    }
}
