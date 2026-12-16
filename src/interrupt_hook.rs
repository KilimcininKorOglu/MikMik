use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::hooks::HookEvent;
use crate::tools::Runtime;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Label {
    pub source: String,
    pub reason: &'static str,
    pub via: Option<&'static str>,
}

impl Label {
    pub fn terminal() -> Label {
        Label { source: "user".into(), reason: "stop", via: Some("terminal") }
    }

    pub fn client(source: &str) -> Label {
        Label { source: source.into(), reason: "stop", via: Some("client") }
    }

    pub fn rewind() -> Label {
        Label { source: "user".into(), reason: "rewind", via: None }
    }

    pub fn permission_denied() -> Label {
        Label { source: "system".into(), reason: "permission_denied", via: None }
    }

    pub fn other() -> Label {
        Label { source: "system".into(), reason: "other", via: None }
    }
}

static PENDING: Mutex<Option<Label>> = Mutex::new(None);

pub fn note(label: Label) {
    *PENDING.lock().unwrap_or_else(|poison| poison.into_inner()) = Some(label);
}

pub fn take() -> Option<Label> {
    PENDING.lock().unwrap_or_else(|poison| poison.into_inner()).take()
}

pub fn fire(rt: &Arc<Runtime>, label: Label) {
    if rt.depth != 0 || !rt.hooks.has(HookEvent::Interrupt) {
        return;
    }
    if crate::config::growthbook_feature("tengu_jolly_tulip") == Some(Value::Bool(false)) {
        return;
    }
    let rt = rt.clone();
    tokio::spawn(async move {
        let effort = rt.effort.lock().ok().map(|level| level.clone()).filter(|level| !level.is_empty());
        let mut fields = vec![("source", json!(label.source)), ("reason", json!(label.reason))];
        if let Some(via) = label.via {
            fields.push(("via", json!(via)));
        }
        let payload = crate::agent::hook_payload(&rt, "Interrupt", None, effort.as_deref(), fields);
        let run = rt.hooks.run_event(HookEvent::Interrupt, Some(&label.source), "", &payload).await;
        if let Ok(session_id) = rt.current_conversation_id() {
            rt.hooks.stream_progress(&run.records, &session_id);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_follow_the_reference_table() {
        assert_eq!(Label::terminal(), Label { source: "user".into(), reason: "stop", via: Some("terminal") });
        assert_eq!(Label::client("session").via, Some("client"));
        assert_eq!(Label::rewind().via, None);
        assert_eq!((Label::permission_denied().source.as_str(), Label::permission_denied().reason), ("system", "permission_denied"));
        assert_eq!((Label::other().source.as_str(), Label::other().reason), ("system", "other"));
    }

    #[test]
    fn a_noted_label_is_taken_once() {
        note(Label::rewind());
        assert_eq!(take(), Some(Label::rewind()));
        assert_eq!(take(), None);
    }
}
