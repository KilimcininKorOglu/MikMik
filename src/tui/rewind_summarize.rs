use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use super::notifications::{Notification, Priority, Tone};
use super::{App, UiItem};
use crate::compact::partial::{self, Direction, Refused};

pub(super) fn offered(app: &App) -> bool {
    !app.remote_attached() && !crate::env_registry::parse_bool(crate::env_registry::process_env("DISABLE_COMPACT").as_deref())
}

fn hint(summary: &str) -> Notification {
    let text = format!("Conversation summarized{}", partial::hint_suffix(summary, &super::transcript_key()));
    Notification::text("summarize-ctrl-o-hint", text, None, Priority::Medium).timeout(Duration::from_secs(8))
}

fn replace_rows(app: &mut App, text: &str, later_twins: usize, direction: Direction, summary: &str) {
    let at = app
        .items
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, item)| matches!(item, UiItem::User(own) if own == text))
        .nth(later_twins)
        .map(|(index, _)| index);
    let row = super::compact_summary_item(summary);
    match direction {
        Direction::From => {
            if let Some(at) = at {
                app.items.truncate(at);
            }
            app.items.push(row);
        }
        Direction::UpTo => {
            let start = usize::from(matches!(app.items.first(), Some(UiItem::Banner)));
            if let Some(at) = at.filter(|at| *at >= start) {
                app.items.drain(start..at);
            }
            app.items.insert(start.min(app.items.len()), row);
        }
    }
}

fn close_with_warning(app: &mut App, text: &str) {
    app.rewind_picker = None;
    app.hint_at = Instant::now();
    app.items.push(UiItem::Warning(text.to_string()));
    app.repin();
}

fn report_failure(app: &mut App, refused: Refused) {
    match &refused {
        Refused::Blocked(_) => {
            let note = Notification::text(
                "compaction-blocked-by-hook",
                "compaction blocked by PreCompact hook",
                Some(Tone::Warning),
                Priority::Immediate,
            );
            app.notifications.add(note, Instant::now());
        }
        Refused::Failed(reason) => {
            if let Some(note) = crate::compact::error_notification(reason, &app.session_id).as_ref().and_then(Notification::from_system) {
                app.notifications.add(note, Instant::now());
            }
        }
    }
    if let Some(picker) = app.rewind_picker.as_mut() {
        picker.report(Some(format!("Couldn't summarize:\n{}", refused.text())), 0);
    }
    app.repin();
}

pub(super) async fn run(app: &mut App, uuid: &str, direction: Direction, context: Option<String>) {
    if app.streaming {
        crate::interrupt_hook::note(crate::interrupt_hook::Label::rewind());
        app.rt.abort.store(true, Ordering::SeqCst);
    }
    let rows = app
        .rt
        .session
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().map(|session| session.transcript_rows()))
        .unwrap_or_default();
    let plan = partial::row_plan(&rows, uuid, direction);
    let split = plan.as_ref().and_then(|plan| partial::locate(&app.messages, &plan.text, plan.later_twins));
    let (Some(plan), Some(split)) = (plan, split) else {
        close_with_warning(app, partial::NOT_IN_CONTEXT);
        return;
    };
    let opts = app.run_options();
    let Some(template) = crate::agent::conversation_template(&app.rt, &opts, &app.messages) else {
        report_failure(app, Refused::Failed(crate::prompt::UnknownBillingOrigin.to_string()));
        return;
    };
    let messages = app.messages.clone();
    let done = match partial::run(&app.rt, &template, &messages, split, &plan, direction, context.as_deref()).await {
        Ok(done) => done,
        Err(refused) => {
            report_failure(app, refused);
            return;
        }
    };
    app.messages = done.messages;
    app.cost += done.cost;
    *app.failed_announcements.lock().unwrap_or_else(|error| error.into_inner()) = None;
    app.last_context_tokens = None;
    replace_rows(app, &plan.text, plan.later_twins, direction, &done.summary);
    app.rewind_picker = None;
    app.hint_at = Instant::now();
    if direction == Direction::From {
        if let Some(draft) = crate::checkpoints::conversation_plan(&rows, uuid, false).and_then(|plan| plan.draft) {
            app.restore_rewind_draft(draft, false);
        }
    }
    app.notifications.add(hint(&done.summary), Instant::now());
    app.repin();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hint_names_the_transcript_key() {
        let summary = crate::compact::summary_section("<summary>x</summary>", &[], std::path::Path::new("/t.jsonl"), &[]);
        let note = hint(&summary);
        assert_eq!(note.key, "summarize-ctrl-o-hint");
        assert_eq!(note.priority, Priority::Medium);
        assert_eq!(note.timeout, Duration::from_secs(8));
        assert!(note.plain().starts_with("Conversation summarized ("), "{}", note.plain());
        assert!(note.plain().ends_with(" for the summary)"), "{}", note.plain());
    }
}
