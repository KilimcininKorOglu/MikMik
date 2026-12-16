use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::mpsc::UnboundedSender;

use crate::agent::{AgentEvent, PermissionResponse};
use crate::mods::dev_mods::{Answer, Ask, Asker};

use super::{App, UiItem};

pub(super) const PERSON_ONLY: &str = "personOnly";

fn input(ask: &Ask) -> Value {
    let options: Vec<Value> = ask
        .choices
        .iter()
        .map(|choice| json!({ "label": choice.label, "description": choice.description.unwrap_or_default() }))
        .collect();
    json!({
        "questions": [{ "question": ask.question, "header": ask.header, "options": options, "multiSelect": false }],
        "personOnly": ask.person_only,
    })
}

fn answer(ask: &Ask, reply: Result<PermissionResponse, tokio::sync::oneshot::error::RecvError>) -> Answer {
    match reply {
        Ok(PermissionResponse::Allow { input: Some(input), .. }) => {
            match input.get("answers").and_then(|answers| answers.get(&ask.question)).and_then(Value::as_str) {
                Some(text) => match ask.choices.iter().find(|choice| choice.label == text) {
                    Some(choice) => Answer::Chose(choice.value),
                    None => Answer::Declined(Some(text.to_string())),
                },
                None => Answer::Unanswered("no_selection"),
            }
        }
        Ok(PermissionResponse::Allow { input: None, .. } | PermissionResponse::Unanswered) => Answer::Unanswered("no_selection"),
        Ok(PermissionResponse::Deny { feedback }) => Answer::Declined(feedback),
        Ok(PermissionResponse::NotApproved | PermissionResponse::Declined(_)) => Answer::Unanswered("error"),
        Err(_) => Answer::Unanswered("host_closed"),
    }
}

pub(super) fn asker(tx: UnboundedSender<AgentEvent>) -> Asker {
    Arc::new(move |ask: &Ask| {
        let (reply, answered) = tokio::sync::oneshot::channel();
        let event = AgentEvent::PermissionRequest {
            tool: "AskUserQuestion".into(),
            input: input(ask),
            reason: None,
            streak: None,
            auto_deny: None,
            no_always_allow: true,
            requested_by: None,
            reply,
        };
        if tx.send(event).is_err() {
            return Answer::Unanswered("host_closed");
        }
        answer(ask, answered.blocking_recv())
    })
}

static WAITING: AtomicBool = AtomicBool::new(false);
static LOAD_PENDING: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

impl App {
    pub(super) fn service_dev_mods(&mut self) {
        self.service_mods_ui();
        self.service_plugin_load_pending();
        self.service_mod_logs();
        let waiting_for = match &self.permission {
            Some(prompt) if prompt.ask.is_some() => Some("input needed"),
            Some(_) => Some("permission prompt"),
            None if self.elicitation.is_some() => Some("input needed"),
            None => None,
        };
        match waiting_for {
            Some(what) => {
                WAITING.store(true, Ordering::SeqCst);
                crate::mods::session_state("waiting", Some(what));
            }
            None if WAITING.swap(false, Ordering::SeqCst) => {
                crate::mods::session_state(if self.streaming { "busy" } else { "idle" }, None);
            }
            None => {}
        }
    }

    pub(super) fn service_mod_logs(&mut self) {
        for (plugin, text, agent_note) in crate::mods::dev_mods::take_lines() {
            let content = crate::mods::dev_mods::notice_content(&plugin, &text);
            let agent_note = agent_note.as_ref().map(crate::mods::dev_mods::shown_note);
            if let Ok(mut guard) = self.rt.session.lock() {
                if let Some(session) = guard.as_mut() {
                    crate::mods::dev_mods::informational_row(session, &content, agent_note.as_ref());
                }
            }
            append_mod_log(&mut self.items, content, self.pending_move.is_some());
            self.repin();
        }
    }

    fn service_plugin_load_pending(&mut self) {
        use crate::plugin_market::app_state;
        let pending = if !app_state::needs_refresh() { 0 } else if app_state::needs_refresh_to_load() { 2 } else { 1 };
        if LOAD_PENDING.swap(pending, Ordering::SeqCst) == pending {
            return;
        }
        let now = std::time::Instant::now();
        match pending {
            0 => {
                self.notifications.remove("plugin-reload-pending", now);
                self.notifications.remove("plugin-load-pending", now);
            }
            to_load => {
                if to_load == 2 {
                    self.notifications.remove("plugin-reload-pending", now);
                }
                self.notifications.add(super::notifications::plugin_load_pending(to_load == 2), now);
            }
        }
    }
}

fn append_mod_log(items: &mut Vec<UiItem>, content: String, moving: bool) {
    // A directory hook runs before the command writes its echo and result.
    let before_echo = moving
        && matches!(items.last(), Some(UiItem::User(text)) if crate::skills::slash_parts(text).is_some_and(|(name, _)| name == "cd"));
    items.insert(items.len() - usize::from(before_echo), UiItem::SystemNotice(content));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mods::dev_mods::{CHOICES, HEADER};

    #[test]
    fn directory_hook_log_precedes_the_command_echo() {
        let mut items = vec![UiItem::User("/cd next".into())];
        append_mod_log(&mut items, "probe-mod: MOVED claudeMd".into(), true);
        let [UiItem::SystemNotice(text), UiItem::User(echo)] = items.as_slice() else { panic!("missing move log or command") };
        assert_eq!(echo.as_str(), "/cd next");
        let mut lines = Vec::new();
        super::super::misc_panels::notice_lines(text, 100, &super::super::markdown::Theme::default(), &mut lines);
        assert_eq!(lines[0].to_string(), "∷ probe-mod: MOVED claudeMd");
    }

    fn ask() -> Ask {
        Ask { question: crate::mods::dev_mods::question_text(0, true, true), header: HEADER, choices: &CHOICES, person_only: true }
    }

    fn picked(text: &str) -> Result<PermissionResponse, tokio::sync::oneshot::error::RecvError> {
        let ask = ask();
        Ok(PermissionResponse::Allow { updates: Vec::new(), feedback: None, input: Some(json!({ "answers": { ask.question: text } })) })
    }

    #[test]
    fn the_dialogs_reply_reads_as_the_watch_expects() {
        let ask = ask();
        let shown = input(&ask);
        assert_eq!(shown["questions"][0]["header"], "Mods");
        assert_eq!(shown["questions"][0]["options"].as_array().map(Vec::len), Some(3));
        assert_eq!(shown[PERSON_ONLY], true);
        assert_eq!(answer(&ask, picked("Turn them on")), Answer::Chose("allow"));
        assert_eq!(answer(&ask, picked("How does this work?")), Answer::Chose("explain"));
        assert_eq!(answer(&ask, picked("only the theme one")), Answer::Declined(Some("only the theme one".into())));
        assert_eq!(answer(&ask, Ok(PermissionResponse::Deny { feedback: None })), Answer::Declined(None));
        assert_eq!(answer(&ask, Ok(PermissionResponse::NotApproved)), Answer::Unanswered("error"));
        let (gone, answered) = tokio::sync::oneshot::channel::<PermissionResponse>();
        drop(gone);
        assert_eq!(answer(&ask, answered.blocking_recv()), Answer::Unanswered("host_closed"));
    }
}
