use serde_json::{json, Value};

use super::startup::{desktop_host, foreseen, Foreseen};
use super::state::{self, Settled};
use super::text::{reason, NAME, TITLE};

/// A resumed session: its recorded mode and its rows, in file order.
pub struct Session<R> {
    pub repl_mode: Option<bool>,
    pub records: R,
}

#[derive(Default, Debug, PartialEq)]
pub struct Plan {
    pub pin_off: bool,
    pub unpin: bool,
    pub switched: bool,
    /// The conversation used the mode, which is off here: before its next
    /// reply it moves to the ordinary tools for good, and the model is told
    /// so in this reminder.
    pub left: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Recorded {
    Ordinary,
    Code,
    Left,
}

impl Recorded {
    fn row(self, session_id: &str) -> Value {
        if self == Self::Left {
            json!({"type": "repl-mode", "replMode": true, "left": true, "sessionId": session_id})
        } else {
            json!({"type": "repl-mode", "replMode": self == Self::Code, "sessionId": session_id})
        }
    }
}

fn last_mode<'a>(records: impl IntoIterator<Item = &'a Value, IntoIter: DoubleEndedIterator>) -> Option<Recorded> {
    let row = records.into_iter().rev().find(|row| row["type"] == "repl-mode")?;
    Some(match row["replMode"].as_bool()? {
        false => Recorded::Ordinary,
        true if row["left"] == true => Recorded::Left,
        true => Recorded::Code,
    })
}

pub fn recorded_mode<'a>(records: impl IntoIterator<Item = &'a Value, IntoIter: DoubleEndedIterator>) -> Option<bool> {
    last_mode(records).map(|mode| mode == Recorded::Code)
}

fn infer<'a>(records: impl IntoIterator<Item = &'a Value> + Copy) -> Option<bool> {
    let mut repl_result = std::collections::HashSet::new();
    let mut in_pool = std::collections::HashSet::new();
    for row in records {
        if row.get("type").and_then(Value::as_str) != Some("user") { continue; }
        let Some(content) = row.pointer("/message/content").and_then(Value::as_array) else { continue };
        for block in content {
            if block.get("type").and_then(Value::as_str) != Some("tool_result") { continue; }
            let Some(id) = block.get("tool_use_id").and_then(Value::as_str) else { continue };
            let text = match block.get("content") {
                Some(Value::String(text)) => text.clone(),
                Some(Value::Array(parts)) => parts.first().and_then(|part| match part {
                    Value::String(text) => Some(text.clone()),
                    part if part.get("type").and_then(Value::as_str) == Some("text") => part.get("text").and_then(Value::as_str).map(str::to_string),
                    _ => None,
                }).unwrap_or_default(),
                _ => String::new(),
            };
            if block.get("is_error").and_then(Value::as_bool) != Some(true) {
                let trimmed = text.trim_start();
                if trimmed.starts_with("<repl-output") && trimmed[12..].starts_with(|c: char| c.is_whitespace() || c == '>')
                    || trimmed.starts_with("(dispatched #") {
                    repl_result.insert(id.to_string());
                }
                in_pool.insert(id.to_string());
            } else if !text.starts_with("<tool_use_error>Error: No such tool available: ") {
                in_pool.insert(id.to_string());
            }
        }
    }
    let mut mode = None;
    for row in records {
        if row.get("type").and_then(Value::as_str) != Some("assistant") { continue; }
        let Some(content) = row.pointer("/message/content").and_then(Value::as_array) else { continue };
        for block in content {
            if block.get("type").and_then(Value::as_str) != Some("tool_use") { continue; }
            let name = block.get("name").and_then(Value::as_str).unwrap_or("");
            let id = block.get("id").and_then(Value::as_str).unwrap_or("");
            if matches!(name, "REPL" | "Eval") && repl_result.contains(id) {
                mode = Some(true);
            } else if !matches!(name, "REPL" | "Eval" | "Poll") && in_pool.contains(id) {
                mode = Some(false);
            }
        }
    }
    mode
}

fn on_at_start() -> bool {
    state::with(|core| core.pinned_off).unwrap_or_else(super::active)
}

pub fn plan<'a, R: IntoIterator<Item = &'a Value> + Copy>(session: &Session<R>, notify: &mut dyn FnMut(&str)) -> Plan {
    let on = on_at_start();
    if !on {
        if session.repl_mode != Some(true) {
            return Plan::default();
        }
        notify(&leaving_notice());
        return Plan { left: Some(leaving_reminder()), ..Plan::default() };
    }
    let used = session.repl_mode.or_else(|| infer(session.records)).unwrap_or(false);
    let now = super::active();
    if !used {
        notify(&format!("{NAME} is on, but this session isn't using it, so it continues with the ordinary tools. New sessions use {NAME}."));
        return if now { Plan { pin_off: true, switched: true, ..Plan::default() } } else { Plan::default() };
    }
    if now { Plan::default() } else { Plan { unpin: true, switched: true, ..Plan::default() } }
}

pub fn apply(plan: &Plan) {
    // `active_unpinned` reads the same state, so it is asked before the lock is taken.
    let first_pin = plan.pin_off && !plan.unpin && state::with(|core| core.pinned_off.is_none());
    let unpinned = first_pin.then(super::active_unpinned);
    state::with(|core| {
        core.leaving = plan.left.clone().map(|reminder| state::Leaving { reminder, row: None });
        if plan.unpin {
            core.pinned_off = None;
        } else if let Some(active) = unpinned {
            core.pinned_off = Some(active);
        }
    });
}

pub fn in_session(rows: &[Value], id: &str) -> Vec<String> {
    let mut notices = Vec::new();
    let plan = plan(&Session { repl_mode: recorded_mode(rows), records: rows }, &mut |text| notices.push(text.to_string()));
    apply(&plan);
    adopt(rows);
    record(id, false);
    notices
}

pub(crate) fn leaving() -> bool {
    state::with(|core| core.leaving.is_some())
}

/// The move a resume left pending happens as the next reply starts: the
/// conversation is marked as on the ordinary tools, and the reminder goes to
/// the model. Exiting before that keeps the conversation in the mode.
pub fn take_leaving() -> Option<String> {
    state::with(|core| {
        let leaving = core.leaving.take()?;
        if let Some(row) = leaving.row {
            core.recorded = Some(Recorded::Left);
            core.pending_row = Some(row);
        }
        Some(leaving.reminder)
    })
}

/// A new conversation has nothing to move.
pub fn forget_leaving() {
    state::with(|core| core.leaving = None);
}

/// Resume notices wait for the restored screen or the first print-mode prompt.
pub fn hold_notice(text: &str) {
    state::with(|core| core.held_notices.push(text.to_string()));
}

pub fn take_held_notices() -> Vec<String> {
    state::with(|core| std::mem::take(&mut core.held_notices))
}

pub(crate) fn leaving_notice() -> String {
    let why = match state::settled() {
        Settled::Refused(why) => Some(why),
        Settled::NotAsked { turned_off_in: None | Some(state::TurnedOff::Settings | state::TurnedOff::Shell) } => {
            return format!("This session was in {TITLE}, which is off here. Before its next reply, it moves to the ordinary tools and stays on them.");
        }
        Settled::NotAsked { .. } => match foreseen() {
            Foreseen::Refused(why) => Some(why.to_string()),
            Foreseen::Unknown | Foreseen::Allowed => None,
        },
        Settled::On { .. } => None,
    };
    let because = why.as_deref().map(|why| reason(why, desktop_host(), state::marked_by_code_tab())).filter(|text| !text.is_empty());
    let when = if why.as_deref() == Some("model") { "on one of those models" } else { "later" };
    let keep = format!("To keep {NAME}, exit before you send a message and resume the session {when}.");
    match because {
        Some(because) => format!("This session was started in {TITLE}, which isn't available right now: {because}. Before its next reply, it moves to the ordinary tools and stays on them. {keep}"),
        None => format!("This session now uses a different set of tools. This may be temporary. {keep}"),
    }
}

fn leaving_reminder() -> String {
    [
        format!("{NAME} is off in this session."),
        "REPL and Poll no longer work, though they may still be listed. Disregard their descriptions, including the statement that you have no other tools.".to_string(),
        "Call your other tools directly, even where the system prompt or earlier text says to use a script.".to_string(),
        "The variables and functions that your earlier scripts defined are gone.".to_string(),
        "A script whose result you never got won't report it. Some of its steps may have run: check before you repeat them.".to_string(),
        format!("If this conversation later continues in a session that gives you no tools other than REPL and Poll, {NAME} is on there: disregard this reminder."),
    ]
    .join("\n- ")
}

pub fn record(session_id: &str, force: bool) {
    let on = super::active();
    state::with(|core| {
        if !(on || force || core.recorded.is_some()) || core.recorded.is_some_and(|mode| (mode == Recorded::Code) == on) {
            return;
        }
        // A pending move keeps the conversation marked as in the mode until it happens.
        if let Some(leaving) = core.leaving.as_mut() {
            leaving.row = Some(Recorded::Left.row(session_id));
            return;
        }
        let mode = if on { Recorded::Code } else { Recorded::Ordinary };
        core.recorded = Some(mode);
        core.pending_row = Some(mode.row(session_id));
    });
}

pub fn adopt<'a>(records: impl IntoIterator<Item = &'a Value, IntoIter: DoubleEndedIterator>) {
    let recorded = last_mode(records);
    state::with(|core| core.recorded = recorded);
}

pub fn recorded_row(session_id: &str) -> Option<Value> {
    state::with(|core| core.recorded).map(|mode| mode.row(session_id))
}

pub fn take_pending_row() -> Option<Value> {
    state::with(|core| core.pending_row.take())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(kind: &str, content: Value) -> Value {
        json!({"type": kind, "message": {"content": content}})
    }

    #[test]
    fn last_repl_mode_row_wins() {
        let rows = vec![
            json!({"type": "repl-mode", "replMode": true, "sessionId": "a"}),
            json!({"type": "user"}),
            json!({"type": "repl-mode", "replMode": false, "sessionId": "a"}),
        ];
        assert_eq!(recorded_mode(&rows), Some(false));
        assert_eq!(recorded_mode(&rows[1..2]), None);
    }

    #[test]
    fn unrecorded_sessions_are_read_from_their_last_decisive_call() {
        let repl = vec![
            row("assistant", json!([{"type": "tool_use", "id": "1", "name": "REPL", "input": {}}])),
            row("user", json!([{"type": "tool_result", "tool_use_id": "1", "content": "<repl-output eval=\"1\">\n</repl-output>"}])),
        ];
        assert_eq!(infer(&repl), Some(true));
        let ordinary = vec![
            row("assistant", json!([{"type": "tool_use", "id": "1", "name": "Read", "input": {}}])),
            row("user", json!([{"type": "tool_result", "tool_use_id": "1", "content": "text"}])),
        ];
        assert_eq!(infer(&ordinary), Some(false));
        assert_eq!(infer(&[]), None);
    }

    #[test]
    fn pinning_a_plain_conversation_off_does_not_wait_on_the_state_it_holds() {
        let _only = state::TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        state::reset();
        state::settle(Settled::On { source: "test" });
        apply(&Plan { pin_off: true, switched: true, ..Plan::default() });
        assert!(state::with(|core| core.pinned_off).is_some());
        assert_eq!(super::super::banner(), None);
        apply(&Plan { unpin: true, switched: true, ..Plan::default() });
        assert_eq!(state::with(|core| core.pinned_off), None);
        assert_eq!(super::super::banner().as_deref(), Some("Code Mode (experimental) is on"));
        state::reset();
    }

    #[test]
    fn a_code_mode_conversation_resumed_where_the_mode_is_off_moves_to_the_ordinary_tools_for_good() {
        let _only = state::TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        state::reset();
        state::settle(Settled::Refused("model".into()));
        let rows = vec![json!({"type": "repl-mode", "replMode": true, "sessionId": "a"})];
        assert_eq!(
            in_session(&rows, "a"),
            ["This session was started in Code Mode (experimental), which isn't available right now: for now it only works with Opus 5.5, Sonnet 5.5 and later models. Before its next reply, it moves to the ordinary tools and stays on them. To keep Code Mode, exit before you send a message and resume the session on one of those models."]
        );
        // Until the next reply the conversation is still marked as in the mode,
        // so exiting first keeps it there.
        assert_eq!(recorded_row("a"), Some(rows[0].clone()));
        assert_eq!(take_pending_row(), None);
        let reminder = take_leaving().expect("the model is told the mode is off");
        assert!(reminder.contains("REPL and Poll no longer work"));
        assert!(reminder.contains("check before you repeat them"));
        assert!(reminder.ends_with("no tools other than REPL and Poll, Code Mode is on there: disregard this reminder."));
        let left = json!({"type": "repl-mode", "replMode": true, "left": true, "sessionId": "a"});
        assert_eq!(recorded_row("a"), Some(left.clone()));
        assert_eq!(take_pending_row(), Some(left.clone()));
        assert_eq!(take_leaving(), None);

        // The marker it left holds: a later resume finds a conversation on the
        // ordinary tools and has nothing to move.
        state::reset();
        state::settle(Settled::Refused("gate".into()));
        let marked = vec![rows[0].clone(), left];
        assert!(in_session(&marked, "a").is_empty());
        assert_eq!(take_leaving(), None);
        assert_eq!(take_pending_row(), None);
    }

    #[test]
    fn a_session_that_never_used_the_mode_resumes_without_a_notice_where_it_is_off() {
        let _only = state::TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        state::reset();
        assert!(in_session(&[], "a").is_empty());
        assert_eq!(take_leaving(), None);
    }

    #[test]
    fn a_new_conversation_drops_a_move_that_never_happened() {
        let _only = state::TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        state::reset();
        let rows = vec![json!({"type": "repl-mode", "replMode": true, "sessionId": "a"})];
        assert_eq!(in_session(&rows, "a").len(), 1);
        forget_leaving();
        assert_eq!(take_leaving(), None);
        assert_eq!(recorded_row("a"), Some(rows[0].clone()));
    }
}
