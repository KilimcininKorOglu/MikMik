use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::task::JoinHandle;

use super::notifications::{Notification, Priority, Segment, Tone};
use super::{panel, App, UiItem};
use crate::model_switch::{self, Decision, Verdict};

pub(super) const SAVED: &str = " and saved as your default for new sessions";

#[derive(Default)]
pub(super) struct State {
    generation: u64,
    running: Option<Running>,
    queued: VecDeque<Pick>,
}

struct Pick {
    generation: u64,
    value: Option<String>,
    resolved: String,
    effort: Option<String>,
    save_default: bool,
}

struct Running {
    pick: Pick,
    from: String,
    revalidating: bool,
    carried: Vec<String>,
    task: JoinHandle<Result<Verdict, String>>,
}

pub(super) async fn open(app: &mut App) {
    if app.remote_attached() {
        if app.agent.is_some() || app.streaming || app.shell.is_bash() {
            let note = Notification::text(
                "remote-model-picker-unavailable",
                "Use /model to change the model in cloud sessions",
                None,
                Priority::Medium,
            );
            app.notifications.add(note, Instant::now());
            return;
        }
        app.items.push(UiItem::User("/model".into()));
        app.handle_slash("/model").await;
        return;
    }
    app.reload_panel_config();
    let spec = app.settings_rows().iter().find(|row| row.id == "model").and_then(|row| row.dialog.clone());
    if let Some(spec) = spec {
        let mut state = panel::PanelState::dialog("model", spec);
        state.from_key = true;
        app.panel = Some(state);
    }
    app.help_menu = false;
    app.repin();
}

pub(super) fn close(app: &mut App) {
    app.panel = None;
    app.repin();
}

pub(super) fn pick(app: &mut App, session_only: bool) {
    let Some(dialog) = app.panel.take().and_then(|state| state.dialog) else { return };
    app.repin();
    let panel::DialogSpec::Model { effort, models, .. } = &dialog.spec else { return };
    let value = dialog.spec.choice(dialog.sel).map(|choice| choice.id.clone()).filter(|id| !id.is_empty());
    let target = models.get(dialog.sel).map(String::as_str).unwrap_or_default();
    let effort = (dialog.effort_changed && crate::model::supports_effort(target)).then(|| effort.clone());
    let resolved = resolve(value.as_deref());
    let save_default = !session_only && (value.is_none() || !crate::fable_consent::needs_prompt(&resolved));
    app.model_picker.generation += 1;
    let pick = Pick { generation: app.model_picker.generation, value, resolved, effort, save_default };
    if app.model_picker.running.is_some() {
        app.model_picker.queued.push_back(pick);
    } else {
        start(app, pick, false, Vec::new());
    }
}

pub(super) fn service(app: &mut App) {
    if !app.model_picker.running.as_ref().is_some_and(|running| running.task.is_finished()) {
        return;
    }
    let Some(Running { pick, from, revalidating, mut carried, task }) = app.model_picker.running.take() else { return };
    super::frame_clock::changed();
    match futures_util::FutureExt::now_or_never(task) {
        Some(Ok(Ok(mut verdict))) => {
            carried.append(&mut verdict.messages);
            verdict.messages = carried;
            let moved = !matches!(verdict.decision, Decision::Block(_)) && app.session_model() != from;
            if moved && !revalidating {
                start(app, pick, true, verdict.messages);
            } else {
                if moved {
                    verdict.decision = Decision::Block(
                        "the session model changed while a PreModelSwitch hook was running; pick again".into(),
                    );
                }
                finish(app, pick, verdict);
            }
        }
        Some(Ok(Err(error))) => failed(app, &pick, &error),
        Some(Err(error)) => failed(app, &pick, &error.to_string()),
        None => failed(app, &pick, "the check ended without an answer"),
    }
    while app.model_picker.running.is_none() {
        let Some(next) = app.model_picker.queued.pop_front() else { break };
        start(app, next, false, Vec::new());
    }
}

fn start(app: &mut App, pick: Pick, revalidating: bool, carried: Vec<String>) {
    let asks = app.switch_asks(pick.value.as_deref(), &pick.resolved, "picker");
    let probe = !revalidating && super::model_switch_ui::cloud_pick(app, &pick.resolved);
    if !probe && (asks.is_empty() || !model_switch::asked(&app.rt)) {
        finish(app, pick, Verdict { decision: Decision::Proceed, messages: carried, skip_confirm: false });
        return;
    }
    let from = app.session_model();
    let task = super::model_switch_ui::check_task(app, asks, probe.then_some(&pick.resolved));
    app.model_picker.running = Some(Running { pick, from, revalidating, carried, task });
}

fn finish(app: &mut App, pick: Pick, verdict: Verdict) {
    if pick.generation != app.model_picker.generation {
        return;
    }
    let reason = match verdict.decision {
        Decision::Proceed => return apply(app, &pick, &verdict.messages),
        Decision::Block(reason) => reason,
        Decision::Ask(reason) => format!("{} (use /model to confirm)", reason.as_deref().unwrap_or("confirmation required")),
    };
    let text = model_switch::blocked_text(pick.value.as_deref(), &pick.resolved, &reason, &verdict.messages);
    let note = Notification::text("model-switch-blocked", text, Some(Tone::Warning), Priority::Immediate);
    app.notifications.add(note, Instant::now());
}

fn apply(app: &mut App, pick: &Pick, messages: &[String]) {
    let alias = pick.value.clone().unwrap_or_default();
    let saved = pick.save_default.then(|| {
        let base = pick.resolved.trim_end_matches("[1m]");
        crate::config::transact_user_settings(|object| {
            if let Some(effort) = &pick.effort {
                crate::config::set_path_in(object, &["modelSettings", base, "effortLevel"], Some(json!(effort)));
            }
            crate::config::set_path_in(object, &["model"], pick.value.clone().map(Value::String));
            Ok(())
        })
    });
    app.note_switch_source(pick.value.as_deref(), &pick.resolved, "picker");
    let was_fast = crate::fast_mode::session_on();
    let fast = app.adopt_model(&alias, &pick.resolved, pick.effort.is_some());
    let fast = if was_fast { fast.strip_prefix(" \u{b7} Fast mode ON").unwrap_or(fast) } else { fast };
    if let Some(effort) = &pick.effort {
        app.effort = Some(effort.clone());
        *app.rt.effort.lock().unwrap() = effort.clone();
    }
    let mut text = format!("Model set to {}", label(app, pick));
    text.push_str(if matches!(saved, Some(Ok(()))) { SAVED } else { " for this session only" });
    text.push_str(fast);
    if let Some(Err(error)) = &saved {
        text.push_str(&unsaved_note(error));
    }
    if !messages.is_empty() {
        text.push_str(" \u{b7} ");
        text.push_str(&messages.iter().map(|message| model_switch::hook_text(message)).collect::<Vec<_>>().join(" \u{b7} "));
    }
    let segment = Segment { text, tone: None, dim: false, bold: false };
    let mut note = Notification::segments("model-switched", vec![segment], Priority::Immediate);
    if !matches!(saved, Some(Err(_))) {
        note = note.timeout(Duration::from_secs(3));
    }
    app.notifications.add(note, Instant::now());
    app.reload_panel_config();
}

fn failed(app: &mut App, pick: &Pick, error: &str) {
    if pick.generation != app.model_picker.generation {
        return;
    }
    let note = Notification::text(
        "model-switch-blocked",
        format!("Model switch failed: {}", model_switch::hook_text(error)),
        Some(Tone::Warning),
        Priority::Immediate,
    );
    app.notifications.add(note, Instant::now());
}

pub(super) fn unsaved_note(error: &impl std::fmt::Display) -> String {
    let path = crate::config::config_dir().join("settings.json").display().to_string();
    let home = crate::platform::home_dir().map(|home| home.display().to_string()).unwrap_or_default();
    let path = if !home.is_empty() && path.starts_with(&home) { format!("~{}", &path[home.len()..]) } else { path };
    format!(" \u{b7} couldn't save it as your default: {path} can't be written ({error})")
}

pub(super) fn resolve(value: Option<&str>) -> String {
    match value {
        None => crate::agent::default_model(),
        Some(alias) => crate::agent::family_default(alias).unwrap_or_else(|| crate::agent::resolve_model_alias(alias)),
    }
}

fn label(app: &App, pick: &Pick) -> String {
    let Some(value) = &pick.value else {
        if app.rt.api.claude_ai_login() {
            return format!("Default ({})", model_switch::default_label());
        }
        return format!("Default ({})", crate::agent::default_model());
    };
    let shown = if *value == pick.resolved { value.clone() } else { format!("{value} ({})", pick.resolved) };
    let shown = crate::model::access::label(&shown);
    if shown.is_empty() { "unknown model".to_string() } else { shown }
}
